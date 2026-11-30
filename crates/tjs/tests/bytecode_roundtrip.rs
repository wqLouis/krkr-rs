//! The engine writer's smallest container through the runtime reader.
//!
//! The real-file acceptance run uses test3's `system/conductor.tjs` without
//! committing the game file:
//!
//! ```text
//! printf 'class KAGParser {}\n' > /tmp/conductor-prelude.tjs
//! cargo run -q -p tjs --example bytecode_roundtrip -- --execute \
//!   --prelude /tmp/conductor-prelude.tjs /tmp/cond.bin
//! ```

use std::fs;
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use tjs::vm::runtime::exec::bytecode;
use tjs::{CompileOptions, Tjs2Engine};

static VM_LOCK: Mutex<()> = Mutex::new(());

fn vm_lock() -> MutexGuard<'static, ()> {
    match VM_LOCK.lock() {
        Ok(guard) => guard,
        Err(poison) => poison.into_inner(),
    }
}

// reference/krkr2/cpp/core/tjs2/tjsScriptBlock.cpp:522-525 — the writer's
// eight-byte file tag is `TJS2100`; :563-566 writes it before the file size;
// reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:4006-4042 writes each
// context's fields and areas.
#[test]
fn the_minimal_written_container_loads() {
    let _vm_lock = vm_lock();
    let engine = Tjs2Engine::new().expect("the engine starts");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after the epoch")
        .as_nanos();
    let directory = std::env::temp_dir().join(format!(
        "krkr-bytecode-roundtrip-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&directory).expect("the temporary directory is created");
    let path = directory.join("minimal.tjsb");
    let path_text = path.to_str().expect("the temporary path is UTF-8");
    engine
        .compile_script(
            "var x = 1;",
            path_text,
            CompileOptions {
                isresult: false,
                outputdebug: false,
                isexpression: false,
                name: "minimal.tjs",
                lineofs: 0,
            },
        )
        .expect("the one-line script compiles");
    let container = fs::read(&path).expect("the writer creates the container");
    assert_eq!(&container[..8], b"TJS2100\0");
    let block = bytecode::load(&container).expect("the runtime reads the writer's container");
    assert_eq!(block.contexts().len(), 1);
    assert_eq!(block.top_level_index(), Some(0));
    fs::remove_file(&path).expect("the temporary container is removed");
    fs::remove_dir_all(&directory).expect("the temporary directory is removed");
}
