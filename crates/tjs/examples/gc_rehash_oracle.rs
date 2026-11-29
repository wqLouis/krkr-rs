//! Records what the two maintenance calls a script can reach change.
//!
//! `System.doGarbageCollection` runs the engine's collector and
//! `System.doCompact` requests the member tables be rebuilt. Neither answers a
//! value a script can read, so the question is what they *do*: this recorder
//! watches the two things a script can see — whether a `finalize` ran, and the
//! order a dictionary enumerates its members in — around each call.
//!
//! A probe is a short recipe: run a script, optionally run the collector or
//! request the rebuild, then read one expression. The record holds the recipe
//! and the expression's answer, so the check in
//! `tests/gc_rehash.rs` can drive the same steps and compare.
//!
//! The record is written to `tests/fixtures/gc_rehash.txt` atomically: the
//! whole table is written beside the fixture and renamed over it, so a failed
//! run leaves the old record in place.
//!
//! ```sh
//! cargo run -p tjs --example gc_rehash_oracle
//! ```

use std::fs;
use std::path::PathBuf;

use tjs::{Tjs2Engine, TjsValue};

/// The fixture's first line, so that regenerating the record keeps the file
/// self-describing.
const HEADER: &str = "# the engine's answers, recorded by `crates/tjs/examples/gc_rehash_oracle.rs`; regenerate with the command in the example's docs";

/// The class whose instances record that their `finalize` ran.
const SETUP: &str = r#"var finalizes = "";
class Tracked {
    var name;
    function Tracked(value) {
        name = value;
    }
    function finalize() {
        finalizes = finalizes + name;
    }
}
function valuesOf(d) {
    var a = [];
    a.assign(d);
    return a;
}
function orderOf(d) {
    return valuesOf(d).join(",");
}
function countOf(d) {
    return "" + (valuesOf(d).length);
}
function sumOf(d) {
    var a = valuesOf(d);
    var sum = 0;
    for (var i = 0; i < a.length; i++) {
        sum = sum + a[i];
    }
    return "" + sum;
}
"#;

/// The script that starts every probe from the same globals.
const RESET: &str = r#"finalizes = "";
delete this.d;
delete this.snapshot;
"#;

/// One step of a probe.
enum Step {
    /// Run a script.
    Script(&'static str),
    /// Run the collector.
    Collect,
    /// Request the member tables be rebuilt.
    Rehash,
    /// Read the text of an expression.
    Read(&'static str),
}

/// One probe: the id, a readable recipe, and the steps.
struct Probe {
    /// The id the record names the probe by.
    id: &'static str,
    /// The recipe the record writes, so a reader sees what was run.
    recipe: &'static str,
    /// The steps the probe runs.
    steps: &'static [Step],
}

/// The dictionary the rehash probes build.
const BUILD: &str = r#"var d = new Dictionary();
d.key25 = 25; d.k27 = 27; d.v4 = 4; d.e2 = 2; d.key10 = 10; d.at10 = 10;
d.gamma = 1; d.width = 2; d.key15 = 15; d.key47 = 47; d.member_32 = 32;
d.left = 1; d.right = 2; d.top = 3; d.bottom = 4; d.x = 1; d.y = 2; d.z = 3;
d.name = 4; d.value = 5; d.index = 6; d.count = 7; d.size = 8; d.type = 9;
"#;

/// The probes, in the order they run.
const PROBES: &[Probe] = &[
    Probe {
        id: "drop_runs_finalize",
        recipe: "script(drop the last reference);read(finalizes)",
        steps: &[
            Step::Script(RESET),
            Step::Script(r#"function run() { var t = new Tracked("a"); t = void; } run();"#),
            Step::Read("finalizes"),
        ],
    },
    Probe {
        id: "drop_then_collect",
        recipe: "script(drop the last reference);collect;read(finalizes)",
        steps: &[
            Step::Script(RESET),
            Step::Script(r#"function run() { var t = new Tracked("a"); t = void; } run();"#),
            Step::Collect,
            Step::Read("finalizes"),
        ],
    },
    Probe {
        id: "collect_twice",
        recipe: "script(drop the last reference);collect;collect;read(finalizes)",
        steps: &[
            Step::Script(RESET),
            Step::Script(r#"function run() { var t = new Tracked("a"); t = void; } run();"#),
            Step::Collect,
            Step::Collect,
            Step::Read("finalizes"),
        ],
    },
    Probe {
        id: "cycle_without_collect",
        recipe: "script(a cycle keeps itself);read(finalizes)",
        steps: &[
            Step::Script(RESET),
            Step::Script(
                r#"function run() { var t = new Tracked("c"); t.self = t; t = void; } run();"#,
            ),
            Step::Read("finalizes"),
        ],
    },
    Probe {
        id: "cycle_after_collect",
        recipe: "script(a cycle keeps itself);collect;read(finalizes)",
        steps: &[
            Step::Script(RESET),
            Step::Script(
                r#"function run() { var t = new Tracked("c"); t.self = t; t = void; } run();"#,
            ),
            Step::Collect,
            Step::Read("finalizes"),
        ],
    },
    Probe {
        id: "invalidate_runs_finalize",
        recipe: "script(invalidate an instance);read(finalizes)",
        steps: &[
            Step::Script(RESET),
            Step::Script(r#"function run() { var t = new Tracked("d"); invalidate t; } run();"#),
            Step::Read("finalizes"),
        ],
    },
    Probe {
        id: "invalidate_then_collect",
        recipe: "script(invalidate an instance);collect;read(finalizes)",
        steps: &[
            Step::Script(RESET),
            Step::Script(r#"function run() { var t = new Tracked("d"); invalidate t; } run();"#),
            Step::Collect,
            Step::Read("finalizes"),
        ],
    },
    Probe {
        id: "collect_keeps_values",
        recipe: "script(build a dictionary and keep its sum);collect;read(sum)",
        steps: &[
            Step::Script(RESET),
            Step::Script(BUILD),
            Step::Script(r#"var snapshot = sumOf(d);"#),
            Step::Collect,
            Step::Read("snapshot + \"|\" + sumOf(d) + \"|\" + countOf(d)"),
        ],
    },
    Probe {
        id: "order_before_rehash",
        recipe: "script(build a dictionary);read(order)",
        steps: &[
            Step::Script(RESET),
            Step::Script(BUILD),
            Step::Read("orderOf(d)"),
        ],
    },
    Probe {
        id: "order_after_rehash",
        recipe: "script(build a dictionary);rehash;read(order)",
        steps: &[
            Step::Script(RESET),
            Step::Script(BUILD),
            Step::Rehash,
            Step::Read("orderOf(d)"),
        ],
    },
    Probe {
        id: "order_after_two_rehashes",
        recipe: "script(build a dictionary);rehash;rehash;read(order)",
        steps: &[
            Step::Script(RESET),
            Step::Script(BUILD),
            Step::Rehash,
            Step::Rehash,
            Step::Read("orderOf(d)"),
        ],
    },
    Probe {
        id: "order_before_and_after_rehash",
        recipe: "script(build a dictionary, keep the order);rehash;read(before after)",
        steps: &[
            Step::Script(RESET),
            Step::Script(BUILD),
            Step::Script(r#"var snapshot = orderOf(d);"#),
            Step::Rehash,
            Step::Read("snapshot + \"|\" + orderOf(d)"),
        ],
    },
    Probe {
        id: "rehash_keeps_values",
        recipe: "script(build a dictionary);rehash;read(sum|count)",
        steps: &[
            Step::Script(RESET),
            Step::Script(BUILD),
            Step::Rehash,
            Step::Read("sumOf(d) + \"|\" + countOf(d)"),
        ],
    },
    Probe {
        id: "order_after_growth",
        recipe: "script(build a dictionary, add a member, read order)",
        steps: &[
            Step::Script(RESET),
            Step::Script(BUILD),
            Step::Script(r#"d.extra = 1;"#),
            Step::Read("orderOf(d)"),
        ],
    },
];

fn main() {
    let engine = match Tjs2Engine::new() {
        Ok(engine) => engine,
        Err(error) => fail(format_args!("the engine did not start: {error}")),
    };
    if let Err(error) = engine.exec_script_discard_cpp(SETUP, "gc_rehash_setup") {
        fail(format_args!("the engine rejected the setup: {error}"));
    }
    let mut table = String::new();
    table.push_str(HEADER);
    table.push('\n');
    for probe in PROBES {
        let mut answer = String::new();
        for step in probe.steps {
            match step {
                Step::Script(script) => {
                    if let Err(error) = engine.exec_script_discard_cpp(script, "gc_rehash_probe") {
                        fail(format_args!(
                            "probe {}: the script raised: {error}",
                            probe.id
                        ));
                    }
                }
                Step::Collect => {
                    if let Err(error) = engine.do_gc() {
                        fail(format_args!(
                            "probe {}: the collector raised: {error}",
                            probe.id
                        ));
                    }
                }
                Step::Rehash => engine.do_rehash(),
                Step::Read(expression) => {
                    answer = match engine.eval(expression, "gc_rehash_read") {
                        Ok(TjsValue::String(text)) => text,
                        Ok(TjsValue::Integer(value)) => value.to_string(),
                        Ok(other) => fail(format_args!(
                            "probe {}: the read answered {other:?}, not a scalar",
                            probe.id
                        )),
                        Err(error) => {
                            fail(format_args!("probe {}: the read raised: {error}", probe.id))
                        }
                    };
                }
            }
        }
        table.push_str(&format!(
            "{}\t{}\t{}\n",
            probe.id,
            probe.recipe,
            escaped(&answer)
        ));
    }
    let path = fixture_path();
    let temporary = path.with_extension("txt.tmp");
    if let Err(error) = fs::write(&temporary, table) {
        fail(format_args!(
            "the temporary record {} is not writable: {error}",
            temporary.display()
        ));
    }
    if let Err(error) = fs::rename(&temporary, &path) {
        fail(format_args!(
            "the record could not be renamed to {}: {error}",
            path.display()
        ));
    }
    println!("wrote {}", path.display());
}

/// The fixture the record is written to and the check reads.
fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gc_rehash.txt")
}

/// The text escaped so that one probe stays on one line.
fn escaped(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\t' => escaped.push_str("\\t"),
            '\n' => escaped.push_str("\\n"),
            '\\' => escaped.push_str("\\\\"),
            character if character < ' ' => {
                escaped.push_str(&format!("\\x{:02x}", u32::from(character)));
            }
            character => escaped.push(character),
        }
    }
    escaped
}

/// Reports the failure and exits without writing a record.
fn fail(message: std::fmt::Arguments<'_>) -> ! {
    eprintln!("gc_rehash_oracle: {message}");
    std::process::exit(1)
}
