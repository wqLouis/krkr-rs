//! The title screen of a real game, driven headless.
//!
//! A script subclass of a native class publishes its members through an
//! engine anchor, and a member whose value is code belongs to the object that
//! holds it: the engine reaches the member with no explicit receiver of its
//! own and lays the anchor's object in as `this`. If such a member crosses
//! unbound, its `this`-relative code runs against the global object instead.
//! No call fails — the screen is simply wrong. The title layer keeps the
//! rectangle its native constructor gave it (32x32) instead of the size its
//! own `onPaint` copies from the image (1280x720), so the layer clips every
//! child out of its own area, the hit test rejects the buttons, and a click on
//! START reaches nothing. Every offline suite stays green.
//!
//! The test boots the game through [`GameHost`] with the offscreen host (no
//! window is created) and drives the frames it needs, so the state it reads is
//! the state a frame presents. Sizing the title that way costs about 6.5
//! seconds of the app suite; it is the end-to-end guard on the game's own
//! scripts, so it runs whenever the game is mounted rather than hiding behind
//! an ignore flag.
//!
//! Set `KRKR_TEST_GAME` to the game directory and run:
//!
//! ```text
//! KRKR_TEST_GAME=/path/to/game cargo test -p app --test title_screen -- --nocapture
//! ```
//!
//! With the variable unset the test skips with a note (in milliseconds).

use std::path::Path;
use std::time::{Duration, Instant};

use app::{GameHost, Host, HostConfig, InjectedFrameTime};
use platform::{InputEvent, MouseButton, PlatformEvent};
use tjs::TjsValue;

/// One frame of game time: the game runs at 60 Hz.
const FRAME_MS: f64 = 1000.0 / 60.0;

/// The frames driven before the title is forced, so the boot has produced its
/// own scene and the intro scene exists.
const SETTLE_FRAMES: u32 = 10;

/// The frames driven after the title is forced: its constructor builds the
/// layer tree and the first frames project and paint it.
const TITLE_FRAMES: u32 = 30;

/// The frames driven after the click for the release and the button's own
/// reaction to reach it.
const CLICK_FRAMES: u32 = 10;

/// The wall-clock budget of the whole run. A run that exceeds it is a boot
/// that stalled, not a title screen, and it fails with the frame it reached.
const WALL_CLOCK_BUDGET: Duration = Duration::from_secs(180);

/// The rectangle a layer starts with; only the layer's own paint replaces it.
const CONSTRUCTOR_RECT: (i64, i64) = (32, 32);

/// Closes the intro scene and changes to the title through the game's own
/// scene manager.
///
/// The title arrives on its own only after the intro logo's own flow has
/// finished: a one-second timer chain and a played voice put it a minute of
/// game time out, and the flow is skipped by a click. The test does not need
/// that wait, so it closes the intro scene and switches the scene the way a
/// debugger would. The title object under test is the one the game constructs
/// either way.
const FORCE_TITLE: &str = "if (game.getScene(SCENE_LOGO) !== void) \
     game.getScene(SCENE_LOGO).close(); \
     game.changeScene(SCENE_TITLE, false);";

/// Reads an integer the game's script derives.
fn eval_int(game: &GameHost, expression: &str, what: &str) -> i64 {
    match game.vm().eval(expression, "title_screen") {
        Ok(TjsValue::Integer(value)) => value,
        Ok(other) => panic!("{what}: the expression answered {other:?}"),
        Err(error) => panic!("{what}: the expression failed: {error}"),
    }
}

/// Drives `frames` frames, failing past the wall-clock budget.
fn drive(game: &mut GameHost, frames: u32, started: Instant, phase: &str) {
    for frame in 0..frames {
        if started.elapsed() > WALL_CLOCK_BUDGET {
            panic!(
                "{phase}: the run spent over {} s after {frame} of {frames} frames",
                WALL_CLOCK_BUDGET.as_secs()
            );
        }
        game.step(&InjectedFrameTime::new(FRAME_MS), &[])
            .unwrap_or_else(|error| panic!("{phase}: frame {frame} failed: {error}"));
    }
}

/// A real game's title layer takes the image's size, and a click on START
/// reaches the screen that owns the button.
#[test]
fn the_title_screen_sizes_its_layer_and_takes_the_start_click() {
    let Ok(dir) = std::env::var("KRKR_TEST_GAME") else {
        eprintln!("skipping: set KRKR_TEST_GAME to a game directory");
        return;
    };
    if dir.is_empty() {
        eprintln!("skipping: set KRKR_TEST_GAME to a game directory");
        return;
    }
    let dir = Path::new(&dir);
    // The compatibility binding is process-global; one run at a time.
    let _lock = testkit::vm_lock();
    let started = Instant::now();

    let archives = testkit::game_archives(dir).expect("list game directory");
    let host = Host::new(HostConfig::headless()).expect("create host");
    let mut game = GameHost::open(host, archives, dir.to_path_buf()).expect("open game");

    drive(&mut game, SETTLE_FRAMES, started, "the boot");
    game.vm()
        .exec(FORCE_TITLE, "title_screen")
        .expect("force the title");
    drive(&mut game, TITLE_FRAMES, started, "the title");

    // The image the title composites is the game's screen; the title layer's
    // rectangle is what clips and hit-tests its children, and it is the image
    // that sizes it.
    let image_width = eval_int(
        &game,
        "game.getScene(SCENE_TITLE)._image.width",
        "the title image width",
    );
    let image_height = eval_int(
        &game,
        "game.getScene(SCENE_TITLE)._image.height",
        "the title image height",
    );
    let width = eval_int(
        &game,
        "game.getScene(SCENE_TITLE).width",
        "the title layer width",
    );
    let height = eval_int(
        &game,
        "game.getScene(SCENE_TITLE).height",
        "the title layer height",
    );
    assert!(
        image_width > CONSTRUCTOR_RECT.0 && image_height > CONSTRUCTOR_RECT.1,
        "the title image is the game screen, not the constructor's rectangle: \
         {image_width}x{image_height}"
    );
    // A member call lays the object that holds the member into the frame as
    // the call's receiver before the member's code runs:
    // reference/cpp/core/tjs2/tjsInterCodeExec.cpp:659-707
    assert_eq!(
        (width, height),
        (image_width, image_height),
        "the title layer did not take the image's size; a layer left at the \
         constructor's {CONSTRUCTOR_RECT:?} rectangle clips every child and \
         rejects the hit test"
    );

    // The buttons hang off two group layers under the title; sum the columns
    // of the chain so the point is the button's absolute position, whatever
    // the groups are placed at.
    let mut left = 0;
    let mut top = 0;
    for expression in ["", ".parent", ".parent.parent", ".parent.parent.parent"] {
        left += eval_int(
            &game,
            &format!("game.getScene(SCENE_TITLE).btnStart{expression}.left"),
            "the button's position",
        );
        top += eval_int(
            &game,
            &format!("game.getScene(SCENE_TITLE).btnStart{expression}.top"),
            "the button's position",
        );
    }
    let button_width = eval_int(
        &game,
        "game.getScene(SCENE_TITLE).btnStart.width",
        "the button width",
    );
    let button_height = eval_int(
        &game,
        "game.getScene(SCENE_TITLE).btnStart.height",
        "the button height",
    );
    // The script's coordinates are VM pixels and the input events carry
    // device pixels, so the click point goes through the presentation's own
    // mapping.
    let translation = game
        .host()
        .translation()
        .expect("the logical screen fits the framebuffer");
    let centre = (
        left as f32 + button_width as f32 / 2.0,
        top as f32 + button_height as f32 / 2.0,
    );
    let (x, y) = translation.to_device_point(centre);
    let press = [
        PlatformEvent::Input(InputEvent::PointerMoved { x, y }),
        PlatformEvent::Input(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        }),
    ];
    let release = [PlatformEvent::Input(InputEvent::MouseButton {
        button: MouseButton::Left,
        pressed: false,
    })];
    game.step(&InjectedFrameTime::new(FRAME_MS), &press)
        .expect("the press frame");
    game.step(&InjectedFrameTime::new(FRAME_MS), &release)
        .expect("the release frame");
    drive(&mut game, CLICK_FRAMES, started, "the click");

    let decided = eval_int(
        &game,
        "game.getScene(SCENE_TITLE)._decideMenu ? 1 : 0",
        "the title's decision",
    );
    // A button's click reaches the screen that owns it when the hit test
    // accepts the button's layer and the handler runs with that screen as its
    // receiver: reference/cpp/core/tjs2/tjsInterCodeExec.cpp:659-707
    assert_eq!(
        decided, 1,
        "the START click did not reach the title screen (clicked at \
         {centre:?} VM pixels, {x},{y} device pixels)"
    );
}
