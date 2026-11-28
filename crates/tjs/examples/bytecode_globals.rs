//! What a compiled container's run leaves on the global object.
//!
//! The compiled-script loader builds one context object per context of the
//! container and registers each context's members on its parent. This program
//! runs a container and the same script as text on two fresh engines, then
//! lists the engine's global object members after each run and prints the
//! difference. A name that only the container's run puts there is a leak from
//! the loader.
//!
//! It then runs the game's shape: a container first, and a text script whose
//! class body declares a member with an initialiser, which is the statement
//! the title stops at.
//!
//! ```sh
//! cargo run -p tjs --example bytecode_globals
//! ```

use std::fs;
use std::path::PathBuf;
use std::rc::Rc;

use tjs::Tjs2Engine;
use tjs::vm::runtime::bridge::global_members;
use tjs::vm::runtime::engine::{
    ScriptOptions, run_loaded_with_members_options, run_with_members_options,
};
use tjs::vm::runtime::exec::bytecode;

/// The class body the title stops at, as the game writes it.
const CLASS_BODY: &str = "class DisposableTimers {\n    var _list = [];\n}\n";

fn main() {
    let fixtures =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../compat/tests/fixtures/bytecode");
    for stem in ["class_methods", "context_object"] {
        let container = fixtures.join(format!("{stem}.tjsb"));
        let text = fixtures.join(format!("{stem}.tjs"));
        let bytes = match fs::read(&container) {
            Ok(bytes) => bytes,
            Err(error) => fail(format_args!(
                "{} is not readable: {error}",
                container.display()
            )),
        };
        let source = match fs::read_to_string(&text) {
            Ok(source) => source,
            Err(error) => fail(format_args!("{} is not readable: {error}", text.display())),
        };
        println!("== {stem}");
        let container_members = run_container(&bytes, stem);
        let text_members = run_text(&source, stem);
        println!(
            "  the container's run leaves {} global member(s)",
            container_members.len()
        );
        println!(
            "  the text run leaves        {} global member(s)",
            text_members.len()
        );
        report(
            "only after the container",
            &container_members,
            &text_members,
        );
        report("only after the text", &text_members, &container_members);
        // the game's shape: the container first, then a later text script
        let after = container_then_class(&bytes, stem);
        let control = class_alone();
        println!("  class body alone:            {control}");
        println!("  class body after container:  {after}");
    }
}

/// The global members after the baseline and after the container's run.
fn run_container(bytes: &[u8], name: &str) -> Vec<String> {
    let engine = fresh();
    let baseline = members(&engine);
    let block = match bytecode::load(bytes) {
        Ok(block) => block,
        Err(error) => fail(format_args!("{name}: the container does not load: {error}")),
    };
    let globals = global_members();
    match run_loaded_with_members_options(
        Rc::clone(&engine),
        block,
        globals,
        name,
        ScriptOptions::default(),
    ) {
        Ok(answer) => println!("  the container answers {answer:?}"),
        Err(failure) => println!("  the container fails: {}", failure.diagnostic()),
    }
    let after = members(&engine);
    let mut added = after.clone();
    added.retain(|member| !baseline.contains(member));
    let mut removed = baseline;
    removed.retain(|member| !after.contains(member));
    println!("  the container adds: {added:?}");
    if !removed.is_empty() {
        println!("  the container removes: {removed:?}");
    }
    added
}

/// The global members a text run of the same script adds.
fn run_text(source: &str, name: &str) -> Vec<String> {
    let engine = fresh();
    let baseline = members(&engine);
    let globals = global_members();
    match run_with_members_options(
        Rc::clone(&engine),
        source,
        name,
        globals,
        ScriptOptions::default(),
    ) {
        Ok(answer) => println!("  the text answers {answer:?}"),
        Err(failure) => println!("  the text fails: {}", failure.diagnostic()),
    }
    let after = members(&engine);
    let mut added = after.clone();
    added.retain(|member| !baseline.contains(member));
    added
}

/// A container's run, then the class body as a second text script.
fn container_then_class(bytes: &[u8], name: &str) -> String {
    let engine = fresh();
    let block = match bytecode::load(bytes) {
        Ok(block) => block,
        Err(error) => fail(format_args!("{name}: the container does not load: {error}")),
    };
    let globals = global_members();
    if let Err(failure) = run_loaded_with_members_options(
        Rc::clone(&engine),
        block,
        Rc::clone(&globals),
        name,
        ScriptOptions::default(),
    ) {
        return format!("the container failed first: {}", failure.diagnostic());
    }
    match run_with_members_options(
        engine,
        CLASS_BODY,
        "class_body",
        globals,
        ScriptOptions::default(),
    ) {
        Ok(answer) => format!("ok {answer:?}"),
        Err(failure) => format!("raise {}", failure.diagnostic()),
    }
}

/// The class body alone, as the control.
fn class_alone() -> String {
    let engine = fresh();
    match run_with_members_options(
        engine,
        CLASS_BODY,
        "class_body",
        global_members(),
        ScriptOptions::default(),
    ) {
        Ok(answer) => format!("ok {answer:?}"),
        Err(failure) => format!("raise {}", failure.diagnostic()),
    }
}

/// A fresh engine.
fn fresh() -> Rc<Tjs2Engine> {
    match Tjs2Engine::new() {
        Ok(engine) => Rc::new(engine),
        Err(error) => fail(format_args!("the engine did not start: {error}")),
    }
}

/// The engine's global object members, sorted.
fn members(engine: &Tjs2Engine) -> Vec<String> {
    let global = match engine.global_object() {
        Ok(global) => global,
        Err(error) => fail(format_args!("the global object is not reachable: {error}")),
    };
    let mut names = match engine.enum_members(global.raw_id()) {
        Ok(names) => names,
        Err(error) => fail(format_args!("the global members are not readable: {error}")),
    };
    names.sort();
    names
}

/// Prints the names one list holds that the other does not.
fn report(label: &str, one: &[String], other: &[String]) {
    let only: Vec<&String> = one
        .iter()
        .filter(|member| !other.contains(member))
        .collect();
    println!("  {label}: {only:?}");
}

/// Reports the failure and exits.
fn fail(message: std::fmt::Arguments<'_>) -> ! {
    eprintln!("bytecode_globals: {message}");
    std::process::exit(1)
}
