//! Publishing a script subclass to a native constructor keeps its class members.
//!
//! The constructor receives the subclass instance as an object argument. Crossing
//! that argument into the compiled VM publishes the instance and its members; an
//! absent member on the new anchor is not a script-visible missing-member error.

mod common;

use common::vm_lock;

const DEFINE: &str = r#"
class Probe extends Window {
    function Probe() { super.Window(); }
    function readValue() { return 7; }
}
"#;

const USE: &str = r#"
class Item extends MenuItem {
    function Item(window) { super.MenuItem(window, "x"); }
}
var p = new Probe();
var i = new Item(p);
global.answer = p.readValue();
"#;

#[test]
fn a_native_constructor_can_receive_a_script_subclass_instance() {
    let _lock = vm_lock();
    {
        let env = common::Env::new();
        // Class members are installed before the constructor runs, and the native
        // constructor retains its arguments without enumerating their members
        // (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2920-2924`,
        // `reference/krkr2/cpp/core/visual/MenuItemIntf.cpp:45-72`).
        env.run_cpp(DEFINE);
        env.run_cpp(USE);
        assert_eq!(env.eval_int("global.answer"), 7);
    }
    {
        let env = common::Env::with_storage();
        let dir = env.game_dir().expect("the temp game directory");
        std::fs::write(dir.join("define.tjs"), DEFINE).expect("write the class definition");
        std::fs::write(dir.join("use.tjs"), USE).expect("write the constructor call");

        // The same two scripts share one scope through the production storage
        // entry. Publishing `p` to `MenuItem` must not raise for a member that is
        // not yet on the engine anchor
        // (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2708-2745`).
        env.run_rust_storage("define.tjs");
        env.run_rust_storage("use.tjs");
        assert_eq!(env.eval_rust_int("global.answer"), 7);
    }
}
