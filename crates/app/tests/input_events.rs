//! The real game's title screen receives every input event kind headlessly.
//!
//! The test boots the game through [`GameHost`] with the offscreen host and
//! assigns handlers on the game's own `Window`. A layer under that window
//! covers START and records the same events a user produces, while the game's
//! own scripts continue to drive the frame.

use std::path::Path;

use app::{GameHost, Host, HostConfig, InjectedFrameTime};
use platform::{InputEvent, MouseButton, PhysicalKey, PlatformEvent};
use tjs::TjsValue;

/// One frame of game time: the game runs at 60 Hz.
const FRAME_MS: f64 = 1000.0 / 60.0;

/// The frames driven before the title is forced.
const SETTLE_FRAMES: u32 = 10;

/// The frames driven after the title is forced.
const TITLE_FRAMES: u32 = 30;

/// Closes the intro scene and changes to the title through the game's own
/// scene manager.
const FORCE_TITLE: &str = "if (game.getScene(SCENE_LOGO) !== void) \
     game.getScene(SCENE_LOGO).close(); \
     game.changeScene(SCENE_TITLE, false);";

/// Assigns handlers on the game's Window and records window and layer deliveries.
const INSTALL_PROBE: &str = r#"
var krkrInputButton = game.getScene(SCENE_TITLE).btnStart;
global.krkrInputCounts = %[
    windowMove: 0, windowDown: 0, windowUp: 0, windowClick: 0,
    windowWheel: 0, windowKeyDown: 0, windowKeyUp: 0, windowKeyPress: 0,
    windowEnter: 0, windowLeave: 0, windowResize: 0,
    windowActivate: 0, windowDeactivate: 0,
    layerMove: 0, layerDown: 0, layerUp: 0, layerClick: 0,
    layerWheel: 0, layerKeyDown: 0, layerKeyUp: 0, layerKeyPress: 0,
    layerEnter: 0, layerLeave: 0,
    windowX: -1, windowY: -1, layerX: -1, layerY: -1,
    button: -1, wheelDelta: 0, key: -1, process: -1, keyText: ''
];
var krkrInputWindow = Window.mainWindow;
krkrInputWindow.onMouseMove = function(x, y, shift) {
    krkrInputCounts.windowMove += 1;
    krkrInputCounts.windowX = x; krkrInputCounts.windowY = y;
};
krkrInputWindow.onMouseDown = function(x, y, button, shift) {
    krkrInputCounts.windowDown += 1; krkrInputCounts.button = button;
};
krkrInputWindow.onMouseUp = function(x, y, button, shift) {
    krkrInputCounts.windowUp += 1; krkrInputCounts.button = button;
};
krkrInputWindow.onClick = function(x, y) { krkrInputCounts.windowClick += 1; };
krkrInputWindow.onMouseWheel = function(shift, delta, x, y) {
    krkrInputCounts.windowWheel += 1; krkrInputCounts.wheelDelta = delta;
    krkrInputCounts.windowX = x; krkrInputCounts.windowY = y;
};
krkrInputWindow.onKeyDown = function(key, shift) {
    krkrInputCounts.windowKeyDown += 1; krkrInputCounts.key = key;
};
krkrInputWindow.onKeyUp = function(key, shift) {
    krkrInputCounts.windowKeyUp += 1; krkrInputCounts.key = key;
};
krkrInputWindow.onKeyPress = function(key) {
    krkrInputCounts.windowKeyPress += 1; krkrInputCounts.keyText = '' + key;
};
krkrInputWindow.onMouseEnter = function() { krkrInputCounts.windowEnter += 1; };
krkrInputWindow.onMouseLeave = function() { krkrInputCounts.windowLeave += 1; };
krkrInputWindow.onResize = function() { krkrInputCounts.windowResize += 1; };
krkrInputWindow.onActivate = function() { krkrInputCounts.windowActivate += 1; };
krkrInputWindow.onDeactivate = function() { krkrInputCounts.windowDeactivate += 1; };
krkrInputWindow.setSize(game.getScene(SCENE_TITLE).width, game.getScene(SCENE_TITLE).height);
krkrInputWindow.visible = true;
var krkrInputRoot = new Layer(krkrInputWindow, null);
krkrInputRoot.setPos(0, 0);
krkrInputRoot.setSize(game.getScene(SCENE_TITLE).width, game.getScene(SCENE_TITLE).height);
krkrInputRoot.visible = true;
krkrInputRoot.hitThreshold = 0;
var offsetLeft = krkrInputButton.left + krkrInputButton.parent.left
    + krkrInputButton.parent.parent.left + krkrInputButton.parent.parent.parent.left;
var offsetTop = krkrInputButton.top + krkrInputButton.parent.top
    + krkrInputButton.parent.parent.top + krkrInputButton.parent.parent.parent.top;
var krkrInputProbe = new Layer(krkrInputWindow, krkrInputRoot);
krkrInputProbe.setPos(offsetLeft, offsetTop);
krkrInputProbe.setSize(krkrInputButton.width, krkrInputButton.height);
krkrInputProbe.visible = true;
krkrInputProbe.focusable = true;
krkrInputProbe.hitThreshold = 0;
krkrInputWindow.focusedLayer = krkrInputProbe;
krkrInputProbe.onMouseMove = function(x, y, shift) {
    krkrInputCounts.layerMove += 1;
    krkrInputCounts.layerX = x; krkrInputCounts.layerY = y;
};
krkrInputProbe.onMouseDown = function(x, y, button, shift) {
    krkrInputCounts.layerDown += 1; krkrInputCounts.button = button;
};
krkrInputProbe.onMouseUp = function(x, y, button, shift) {
    krkrInputCounts.layerUp += 1; krkrInputCounts.button = button;
};
krkrInputProbe.onClick = function(x, y) { krkrInputCounts.layerClick += 1; };
krkrInputProbe.onMouseWheel = function(shift, delta, x, y) {
    krkrInputCounts.layerWheel += 1; krkrInputCounts.wheelDelta = delta;
    krkrInputCounts.layerX = x; krkrInputCounts.layerY = y;
};
krkrInputProbe.onKeyDown = function(key, shift, process) {
    krkrInputCounts.layerKeyDown += 1;
    krkrInputCounts.key = key; krkrInputCounts.process = process;
};
krkrInputProbe.onKeyUp = function(key, shift, process) {
    krkrInputCounts.layerKeyUp += 1;
    krkrInputCounts.key = key; krkrInputCounts.process = process;
};
krkrInputProbe.onKeyPress = function(key, process) {
    krkrInputCounts.layerKeyPress += 1;
    krkrInputCounts.keyText = '' + key; krkrInputCounts.process = process;
};
krkrInputProbe.onMouseEnter = function() { krkrInputCounts.layerEnter += 1; };
krkrInputProbe.onMouseLeave = function() { krkrInputCounts.layerLeave += 1; };
"#;

/// Clears every counter and recorded argument.
const RESET_COUNTS: &str = r#"
krkrInputCounts.windowMove = 0; krkrInputCounts.windowDown = 0;
krkrInputCounts.windowUp = 0; krkrInputCounts.windowClick = 0;
krkrInputCounts.windowWheel = 0; krkrInputCounts.windowKeyDown = 0;
krkrInputCounts.windowKeyUp = 0; krkrInputCounts.windowKeyPress = 0;
krkrInputCounts.windowEnter = 0; krkrInputCounts.windowLeave = 0;
krkrInputCounts.windowResize = 0; krkrInputCounts.windowActivate = 0;
krkrInputCounts.windowDeactivate = 0; krkrInputCounts.layerMove = 0;
krkrInputCounts.layerDown = 0; krkrInputCounts.layerUp = 0;
krkrInputCounts.layerClick = 0; krkrInputCounts.layerWheel = 0;
krkrInputCounts.layerKeyDown = 0; krkrInputCounts.layerKeyUp = 0;
krkrInputCounts.layerKeyPress = 0; krkrInputCounts.layerEnter = 0;
krkrInputCounts.layerLeave = 0; krkrInputCounts.windowX = -1;
krkrInputCounts.windowY = -1; krkrInputCounts.layerX = -1;
krkrInputCounts.layerY = -1; krkrInputCounts.button = -1;
krkrInputCounts.wheelDelta = 0; krkrInputCounts.key = -1;
krkrInputCounts.process = -1; krkrInputCounts.keyText = '';
"#;

/// Removes the probe layers and leaves the game's own window open.
const REMOVE_PROBE: &str = r#"
invalidate krkrInputProbe;
invalidate krkrInputRoot;
"#;

/// Reads an integer the probe's script derives.
fn eval_int(game: &GameHost, expression: &str, what: &str) -> i64 {
    match game.vm().eval(expression, "input_events") {
        Ok(TjsValue::Integer(value)) => value,
        Ok(other) => panic!("{what}: the expression answered {other:?}"),
        Err(error) => panic!("{what}: the expression failed: {error}"),
    }
}

/// Drives `frames` frames without input.
fn drive(game: &mut GameHost, frames: u32) {
    for _ in 0..frames {
        game.step(&InjectedFrameTime::new(FRAME_MS), &[])
            .expect("a headless game frame");
    }
}

/// Drives one frame with `events`.
fn step(game: &mut GameHost, events: &[PlatformEvent]) {
    game.step(&InjectedFrameTime::new(FRAME_MS), events)
        .expect("a headless input frame");
}

/// Clears the probe's observations.
fn reset(game: &GameHost) {
    game.vm()
        .exec(RESET_COUNTS, "input_events")
        .expect("reset counters");
}

/// A left-button press or release at the current pointer position.
fn left(pressed: bool) -> PlatformEvent {
    PlatformEvent::Input(InputEvent::MouseButton {
        button: MouseButton::Left,
        pressed,
    })
}

/// A right-button press or release at the current pointer position.
fn right(pressed: bool) -> PlatformEvent {
    PlatformEvent::Input(InputEvent::MouseButton {
        button: MouseButton::Right,
        pressed,
    })
}

/// The real title screen receives pointer, wheel, key, leave, resize and focus
/// events through the production adapter, without opening a window.
#[test]
fn the_real_title_receives_each_input_event_kind_headlessly() {
    let Ok(dir) = std::env::var("KRKR_TEST_GAME") else {
        eprintln!("skipping: set KRKR_TEST_GAME to a game directory");
        return;
    };
    if dir.is_empty() {
        eprintln!("skipping: set KRKR_TEST_GAME to a game directory");
        return;
    }
    let dir = Path::new(&dir);
    let _lock = testkit::vm_lock();
    let archives = testkit::game_archives(dir).expect("list game directory");
    let host = Host::new(HostConfig::headless()).expect("create the offscreen host");
    let mut game = GameHost::open(host, archives, dir.to_path_buf()).expect("open game");

    drive(&mut game, SETTLE_FRAMES);
    game.vm()
        .exec(FORCE_TITLE, "input_events")
        .expect("force the title");
    drive(&mut game, TITLE_FRAMES);
    game.vm()
        .exec(INSTALL_PROBE, "input_events")
        .expect("install the input probe");

    let mut offset_left = 0;
    let mut offset_top = 0;
    for expression in ["", ".parent", ".parent.parent", ".parent.parent.parent"] {
        offset_left += eval_int(
            &game,
            &format!("game.getScene(SCENE_TITLE).btnStart{expression}.left"),
            "the button's absolute left",
        );
        offset_top += eval_int(
            &game,
            &format!("game.getScene(SCENE_TITLE).btnStart{expression}.top"),
            "the button's absolute top",
        );
    }
    let width = eval_int(
        &game,
        "game.getScene(SCENE_TITLE).btnStart.width",
        "the button width",
    );
    let height = eval_int(
        &game,
        "game.getScene(SCENE_TITLE).btnStart.height",
        "the button height",
    );
    let centre = (
        offset_left as f32 + width as f32 / 2.0,
        offset_top as f32 + height as f32 / 2.0,
    );
    let translation = game
        .host()
        .translation()
        .expect("the logical screen fits the framebuffer");
    let (device_x, device_y) = translation.to_device_point(centre);
    let moved = PlatformEvent::Input(InputEvent::PointerMoved {
        x: device_x,
        y: device_y,
    });
    let expected_x = centre.0.round() as i64;
    let expected_y = centre.1.round() as i64;

    // reference/krkr2/cpp/core/visual/WindowIntf.cpp:361-373 and
    // reference/krkr2/cpp/core/visual/LayerIntf.cpp:3438-3447 — a move reaches
    // the window and the hit layer, and the layer receives local coordinates.
    reset(&game);
    step(&mut game, std::slice::from_ref(&moved));
    assert_eq!(
        eval_int(&game, "krkrInputCounts.windowMove", "window moves"),
        1
    );
    assert_eq!(
        eval_int(&game, "krkrInputCounts.layerMove", "layer moves"),
        1
    );
    assert_eq!(
        eval_int(&game, "krkrInputCounts.windowEnter", "window enter"),
        1
    );
    assert_eq!(
        eval_int(&game, "krkrInputCounts.layerEnter", "layer enter"),
        1
    );
    assert_eq!(
        eval_int(&game, "krkrInputCounts.windowX", "window x"),
        expected_x
    );
    assert_eq!(
        eval_int(&game, "krkrInputCounts.windowY", "window y"),
        expected_y
    );
    assert_eq!(
        eval_int(&game, "krkrInputCounts.layerX", "layer x"),
        width / 2
    );
    assert_eq!(
        eval_int(&game, "krkrInputCounts.layerY", "layer y"),
        height / 2
    );

    // reference/krkr2/cpp/core/visual/WindowIntf.cpp:311-358 and
    // reference/krkr2/cpp/core/visual/LayerManager.cpp:358-422 — a press and
    // release reach both targets, and the release completes one left click.
    reset(&game);
    step(&mut game, &[left(true), left(false)]);
    for field in [
        "windowDown",
        "windowUp",
        "windowClick",
        "layerDown",
        "layerUp",
        "layerClick",
    ] {
        assert_eq!(
            eval_int(&game, &format!("krkrInputCounts.{field}"), field),
            1,
            "{field} did not receive the left click"
        );
    }

    // reference/krkr2/cpp/core/visual/LayerManager.cpp:358-372 — a click is a
    // press/release pair, not an unmatched release inside the sequence window.
    reset(&game);
    step(&mut game, &[left(false)]);
    assert_eq!(
        eval_int(&game, "krkrInputCounts.windowUp", "unmatched window up"),
        1
    );
    assert_eq!(
        eval_int(&game, "krkrInputCounts.layerUp", "unmatched layer up"),
        1
    );
    assert_eq!(
        eval_int(
            &game,
            "krkrInputCounts.windowClick",
            "unmatched window click"
        ),
        0
    );
    assert_eq!(
        eval_int(&game, "krkrInputCounts.layerClick", "unmatched layer click"),
        0
    );

    // reference/krkr2/cpp/core/visual/WindowIntf.cpp:335-358 — right-click is
    // delivered as button code 1 to the window and the hit layer.
    reset(&game);
    step(&mut game, &[right(true), right(false)]);
    for field in ["windowDown", "windowUp", "layerDown", "layerUp"] {
        assert_eq!(
            eval_int(&game, &format!("krkrInputCounts.{field}"), field),
            1,
            "{field} did not receive the right click"
        );
    }
    assert_eq!(
        eval_int(&game, "krkrInputCounts.button", "right button code"),
        1
    );

    // reference/krkr2/cpp/core/visual/WindowIntf.cpp:534-545 and
    // reference/krkr2/cpp/core/visual/LayerIntf.cpp:3882-3889 — wheel input
    // reaches the window and its focused layer with the reference delta.
    reset(&game);
    step(
        &mut game,
        &[PlatformEvent::Input(InputEvent::Wheel { delta: 1.0 })],
    );
    assert_eq!(
        eval_int(&game, "krkrInputCounts.windowWheel", "window wheel"),
        1
    );
    assert_eq!(
        eval_int(&game, "krkrInputCounts.layerWheel", "layer wheel"),
        1
    );
    assert_eq!(
        eval_int(&game, "krkrInputCounts.wheelDelta", "wheel delta"),
        120
    );

    // reference/krkr2/cpp/core/visual/WindowIntf.cpp:485-521 and
    // reference/krkr2/cpp/core/visual/LayerIntf.cpp:3844-3877 — key edges and
    // committed text reach both targets, with the layer's process flag.
    reset(&game);
    step(
        &mut game,
        &[
            PlatformEvent::Input(InputEvent::Key {
                code: PhysicalKey::Enter,
                pressed: true,
            }),
            PlatformEvent::Input(InputEvent::Key {
                code: PhysicalKey::Enter,
                pressed: false,
            }),
            PlatformEvent::Input(InputEvent::Text("x".into())),
        ],
    );
    for field in [
        "windowKeyDown",
        "windowKeyUp",
        "windowKeyPress",
        "layerKeyDown",
        "layerKeyUp",
        "layerKeyPress",
    ] {
        assert_eq!(
            eval_int(&game, &format!("krkrInputCounts.{field}"), field),
            1,
            "{field} did not receive the key event"
        );
    }
    assert_eq!(eval_int(&game, "krkrInputCounts.key", "virtual key"), 13);
    assert_eq!(
        eval_int(&game, "krkrInputCounts.process", "layer process flag"),
        1
    );
    assert_eq!(
        eval_int(&game, "krkrInputCounts.keyText === 'x'", "text key"),
        1
    );

    // reference/krkr2/cpp/core/visual/WindowIntf.cpp:476-483 — a pointer leave
    // reaches the window, and the manager's hit-test transition leaves the layer.
    reset(&game);
    step(&mut game, &[PlatformEvent::Input(InputEvent::PointerLeft)]);
    assert_eq!(
        eval_int(&game, "krkrInputCounts.windowLeave", "window leave"),
        1
    );
    assert_eq!(
        eval_int(&game, "krkrInputCounts.layerLeave", "layer leave"),
        1
    );

    // reference/krkr2/cpp/core/visual/LayerManager.cpp:588-592 — mouse capture
    // keeps the layer entered while the pointer is outside; the release still
    // reaches the capturing layer.
    reset(&game);
    step(
        &mut game,
        &[
            moved.clone(),
            left(true),
            PlatformEvent::Input(InputEvent::PointerLeft),
        ],
    );
    assert_eq!(
        eval_int(
            &game,
            "krkrInputCounts.windowLeave",
            "captured window leave"
        ),
        1
    );
    assert_eq!(
        eval_int(&game, "krkrInputCounts.layerLeave", "captured layer leave"),
        0
    );
    step(&mut game, &[left(false)]);
    assert_eq!(
        eval_int(&game, "krkrInputCounts.layerUp", "captured layer up"),
        1
    );

    // reference/krkr2/cpp/core/visual/WindowIntf.cpp:302-309 — resize is a
    // window event with no layer delivery.
    let surface = game.host().surface_size();
    reset(&game);
    step(&mut game, &[PlatformEvent::Resized(surface.0, surface.1)]);
    assert_eq!(
        eval_int(&game, "krkrInputCounts.windowResize", "window resize"),
        1
    );

    // reference/krkr2/cpp/core/visual/WindowIntf.cpp:556-570 — focus gain and
    // loss are separate window events.
    reset(&game);
    step(
        &mut game,
        &[PlatformEvent::Focused(true), PlatformEvent::Focused(false)],
    );
    assert_eq!(
        eval_int(&game, "krkrInputCounts.windowActivate", "window activate"),
        1
    );
    assert_eq!(
        eval_int(
            &game,
            "krkrInputCounts.windowDeactivate",
            "window deactivate"
        ),
        1
    );

    // reference/krkr2/cpp/core/base/EventIntf.cpp:436-460 — the queue is
    // drained in arrival order. The default adapter bounds one frame's
    // dispatch by wall clock, so a batch larger than that budget is drained
    // over the following frames; every event still arrives, in order, and no
    // frame loses its tail.
    reset(&game);
    let resized = PlatformEvent::Resized(surface.0, surface.1);
    let batch = vec![resized; 64];
    step(&mut game, &batch);
    let mut delivered = eval_int(&game, "krkrInputCounts.windowResize", "batched resizes");
    for _ in 0..16 {
        if delivered >= 64 {
            break;
        }
        step(&mut game, &[]);
        delivered = eval_int(&game, "krkrInputCounts.windowResize", "batched resizes");
    }
    assert_eq!(delivered, 64, "every queued event is eventually delivered");

    game.vm()
        .exec(REMOVE_PROBE, "input_events")
        .expect("remove the input probe");
}
