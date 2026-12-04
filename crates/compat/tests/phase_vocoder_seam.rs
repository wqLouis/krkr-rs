//! The `WaveSoundBuffer.PhaseVocoder` class registered through the Rust
//! seam. Every assertion cites the reference behaviour it pins.

mod common;

use common::vm_lock;
use compat::CompatHost;
use tjs::{Tjs2Engine, TjsValue};

/// One bound VM; the host drops before the engine.
struct Env {
    _host: CompatHost,
    engine: Box<Tjs2Engine>,
}

impl Env {
    fn new() -> Env {
        let engine = Box::new(Tjs2Engine::new().expect("the VM starts"));
        let mut host = CompatHost::new();
        host.install(&engine).expect("the compat surface installs");
        common::link_all_builtins(&engine);
        Env {
            _host: host,
            engine,
        }
    }

    fn run(&self, script: &str) {
        self.engine
            .exec_script(script, "phase-vocoder-seam")
            .unwrap_or_else(|error| panic!("script {script:?} failed: {error}"));
    }

    fn out(&self) -> String {
        match self
            .engine
            .eval("out", "phase-vocoder-seam")
            .expect("read succeeds")
        {
            TjsValue::String(text) => text,
            other => format!("{other:?}"),
        }
    }
}

/// The constructor defaults and the opaque filter token are reachable through
/// the seam's member table. The class publishes no `count` member.
///
/// reference/cpp/core/sound/PhaseVocoderFilter.cpp:43-52
/// reference/cpp/core/sound/PhaseVocoderFilter.cpp:140-145
#[test]
fn defaults_and_interface_are_reachable() {
    let _lock = vm_lock();
    let env = Env::new();
    env.run(
        "var out = ''; var f = new __TvpPhaseVocoder(); \
         out = typeof f.interface + ':' + ((f.interface > 0) ? 1 : 0) + ':' + \
         f.window + ':' + f.overlap + ':' + f.pitch + ':' + f.time + ':' + \
         typeof f.count;",
    );
    assert_eq!(env.out(), "Integer:1:4096:0:1:1:undefined");
}

/// Every setter round-trips through the one compat callback behind the seam.
///
/// reference/cpp/core/sound/PhaseVocoderFilter.cpp:91-125
#[test]
fn setters_round_trip() {
    let _lock = vm_lock();
    let env = Env::new();
    env.run(
        "var out = ''; var f = new __TvpPhaseVocoder(); \
         f.window = 1024; f.overlap = 4; f.pitch = 1.5; f.time = 2.0; \
         out = f.window + ':' + f.overlap + ':' + f.pitch + ':' + f.time;",
    );
    assert_eq!(env.out(), "1024:4:1.5:2");
}

/// A window outside the reference's power-of-two range raises the reference's
/// message; the typed error must cross the seam unchanged.
///
/// reference/cpp/core/sound/PhaseVocoderFilter.cpp:170-188
#[test]
fn invalid_window_raises() {
    let _lock = vm_lock();
    let env = Env::new();
    env.run(
        "var out = ''; var f = new __TvpPhaseVocoder(); \
         try { f.window = 1000; out = 'no-raise'; } \
         catch (e) { out = e.message; }",
    );
    assert_eq!(env.out(), "Invalid window size must be in 64 to 32768");
}

/// An overlap outside the reference's set raises the reference's message.
///
/// reference/cpp/core/sound/PhaseVocoderFilter.cpp:191-205
#[test]
fn invalid_overlap_raises() {
    let _lock = vm_lock();
    let env = Env::new();
    env.run(
        "var out = ''; var f = new __TvpPhaseVocoder(); \
         try { f.overlap = 3; out = 'no-raise'; } \
         catch (e) { out = e.message; }",
    );
    assert_eq!(env.out(), "Invalid overlap count must be in 2 to 32");
}

/// `finalize` is the class's void native method and reaches the same table.
///
/// reference/cpp/core/tjs2/tjsNative.h:375-376
#[test]
fn finalize_is_a_void_member() {
    let _lock = vm_lock();
    let env = Env::new();
    env.run(
        "var out = ''; var f = new __TvpPhaseVocoder(); \
         out = typeof f.finalize + ':' + ('' + f.finalize());",
    );
    assert_eq!(env.out(), "Object:");
}
