//! `Layer.absolute` on a script subclass: the constructor's bare assignment
//! reaches the native property the base constructor attached.
//!
//! The game defines `class Logo extends Layer`, calls `super.Layer(win,
//! win.primaryLayer)` and then writes `absolute = LAYER_LOGO` in the same
//! constructor. The write is a flagless assignment on the constructor's `this`,
//! so it has to reach the native property through the class chain instead of
//! creating a script member beside it.

mod common;

use common::{Env, vm_lock};

/// The class of the layer named `name` in the attached scene.
fn layer_named<'a>(env: &'a Env, name: &str) -> &'a engine::LayerState {
    env.scene
        .layers
        .iter()
        .find(|layer| layer.name == name)
        .unwrap_or_else(|| panic!("no layer named {name:?}"))
}

/// A storage env whose game directory holds `source` before the storage is
/// mounted, so `Scripts.execStorage` runs it through the Rust executor and
/// bridge path the game's `startup.tjs` uses.
fn storage_env(name: &str, source: &str) -> Env {
    let dir = common::unique_dir("krkr-absolute-receiver");
    std::fs::create_dir_all(&dir).expect("create the game directory");
    std::fs::write(dir.join(name), source).expect("write the storage script");
    Env::with_storage_dirs(dir.clone(), dir)
}

/// A subclass constructor writes `absolute` after `super.Layer(...)`.
///
/// Reference `tTJSNI_BaseLayer::SetAbsoluteOrderIndex`
/// (`reference/cpp/core/visual/LayerIntf.cpp:1445-1452`): a layer with a parent
/// switches the parent into absolute order mode, reorders the siblings and
/// stores the requested index.
#[test]
fn a_subclass_constructor_writes_absolute_to_the_native_layer() {
    let _lock = vm_lock();
    let env = storage_env(
        "absolute_receiver.tjs",
        r#"
        var win = new Window();
        class Logo extends Layer {
            function Logo(win, parent) {
                super.Layer(win, parent);
                name = 'logo';
                absolute = 7;
            }
        }
        var base = new Layer(win, null);
        base.name = 'base';
        var logo = new Logo(win, base);
        "#,
    );
    env.run("Scripts.execStorage('absolute_receiver.tjs');");

    assert_eq!(env.eval_int("logo.parent === base"), 1);
    // reference/cpp/core/visual/LayerIntf.cpp:1445-1452
    assert_eq!(env.eval_int("logo.absolute"), 7);
    assert_eq!(env.eval_int("base.absoluteOrderMode"), 1);
    assert_eq!(layer_named(&env, "logo").z_order, 7);
}

/// The game's `CreateSprCover` shape: a `with (sprite) { .absolute = ...; }`
/// write on a script subclass that itself built a child layer.
///
/// Reference `tTJSNI_BaseLayer::SetAbsoluteOrderIndex`
/// (`reference/cpp/core/visual/LayerIntf.cpp:1445-1452`): the with-object is
/// the receiver, so the sprite's parent switches to absolute order and the
/// sprite stores the index.
#[test]
fn a_with_block_writes_absolute_to_the_subclass_layer() {
    let _lock = vm_lock();
    let env = storage_env(
        "absolute_with.tjs",
        r#"
        var win = new Window();
        class AffineLayer extends Layer {
            var _image;
            function AffineLayer(win, parent) {
                super.Layer(win, parent);
                _image = new global.Layer(win, this);
            }
        }
        class Sprite extends AffineLayer {
            function Sprite(win, parent) {
                super.AffineLayer(win, parent);
            }
        }
        var base = new Layer(win, null);
        base.name = 'base';
        var cover = new Sprite(win, base);
        cover.name = 'cover';
        with(cover) {
            .absolute = 8;
        }
        "#,
    );
    env.run("Scripts.execStorage('absolute_with.tjs');");

    // reference/cpp/core/visual/LayerIntf.cpp:1445-1452
    assert_eq!(env.eval_int("cover.absolute"), 8);
    assert_eq!(env.eval_int("base.absoluteOrderMode"), 1);
    assert_eq!(layer_named(&env, "cover").z_order, 8);
}

/// A parentless layer still refuses the write.
///
/// Reference `tTJSNI_BaseLayer::SetAbsoluteOrderIndex`
/// (`reference/cpp/core/visual/LayerIntf.cpp:1446-1447`) throws
/// `TVPCannotMovePrimaryOrSiblingless` when the layer has no parent.
#[test]
fn a_parentless_layer_refuses_absolute() {
    let _lock = vm_lock();
    let env = storage_env(
        "absolute_parentless.tjs",
        r#"
        var win = new Window();
        var primary = new Layer(win, null);
        primary.absolute = 3;
        "#,
    );
    let error = env
        .eval("Scripts.execStorage('absolute_parentless.tjs')")
        .expect_err("a parentless layer cannot move");

    assert!(
        error.contains("absolute") || error.contains("Layer"),
        "the refusal must name the member or the receiver: {error}"
    );
}

/// The game's `Logo` shape: a three-base chain whose nearest base extends a
/// native class and whose constructor runs `super.Layer(...)`, then a native
/// member write, a native member read and a native method call from the
/// derived instance. The same text runs on the engine first, and the answer it
/// records is what the Rust executor must match.
const GAME_SHAPE: &str = r#"
var win = new Window();
class ActivateLayer extends Layer {
    function ActivateLayer(win, parent) {
        super.Layer(win, parent);
    }
}
class SelectItemNotifyBase {
    function nothing() { return 0; }
}
class SceneBase {
    function alsoNothing() { return 0; }
}
class Logo extends ActivateLayer, SelectItemNotifyBase, SceneBase {
    function Logo(win, parent) {
        ActivateLayer(win, parent);
        name = 'logo';
        absolute = 7;
        setSize(2, 2);
    }
}
var base = new Layer(win, null);
base.name = 'base';
var logo = new Logo(win, base);
logo.setSize(3, 4);
return "" + logo.name + "|" + logo.absolute
    + "|" + base.absoluteOrderMode
    + "|" + logo.width + "|" + logo.height
    + "|" + (logo instanceof 'Layer')
    + "|" + (logo instanceof Layer);
"#;

/// The engine's recorded answer for [`GAME_SHAPE`]. The last field is `0`
/// because `instanceof` compares the text of the class object on the right,
/// which is its handle and not its class name
/// (`reference/krkr2/cpp/core/tjs2/tjsVariant.cpp:187-213`).
const GAME_SHAPE_ANSWER: &str = "logo|7|1|3|4|1|0";

/// The text an engine answer carries.
fn engine_text(answer: tjs::TjsValue) -> String {
    match answer {
        tjs::TjsValue::String(text) => text,
        other => panic!("the engine answered {other:?}, expected a text"),
    }
}

/// A native member write, a native member read and a native method call from
/// a derived instance whose nearest base extends the native class.
///
/// Reference `tTJSNI_BaseLayer::SetAbsoluteOrderIndex`
/// (`reference/krkr2/cpp/core/visual/LayerIntf.cpp:1445-1452`) and
/// `tTJSNI_BaseLayer::SetSize`
/// (`reference/krkr2/cpp/core/visual/LayerIntf.cpp:2250-2252`): the write
/// reaches the native property the base constructor attached, and the method
/// changes the native layer's size.
#[test]
fn a_three_base_chain_reaches_the_native_layer() {
    let _lock = vm_lock();
    let engine_answer = {
        let env = Env::new();
        engine_text(
            env.engine()
                .exec_script_cpp(GAME_SHAPE, "absolute_game_shape_engine")
                .expect("the engine runs the game's shape"),
        )
    };
    assert_eq!(engine_answer, GAME_SHAPE_ANSWER);

    let env = storage_env("absolute_game_shape.tjs", GAME_SHAPE);
    let rust_answer = engine_text(env.eval_ok("Scripts.execStorage('absolute_game_shape.tjs');"));
    assert_eq!(rust_answer, engine_answer);

    assert_eq!(env.eval_int("logo.parent === base"), 1);
    // reference/krkr2/cpp/core/visual/LayerIntf.cpp:1445-1452
    assert_eq!(env.eval_int("logo.absolute"), 7);
    assert_eq!(env.eval_int("base.absoluteOrderMode"), 1);
    // reference/krkr2/cpp/core/visual/LayerIntf.cpp:2250-2252
    assert_eq!(env.eval_int("logo.width"), 3);
    assert_eq!(env.eval_int("logo.height"), 4);
    assert_eq!(layer_named(&env, "logo").z_order, 7);
}
