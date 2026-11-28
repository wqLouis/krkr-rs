//! Per-op execution counts for the Rust interpreter, one script at a time.
//!
//! The table is counts and shares of decoded operations, not time. A count says
//! how often an operation ran; it says nothing about what the operation cost,
//! and two operations with the same count can differ by orders of magnitude.
//! The wall time beside the table is the whole measured run, not a per-op
//! attribution.
//!
//! ```sh
//! cargo run --release -p tjs --features op-count --example op_cost -- --corpus arith
//! cargo run --release -p tjs --features op-count --example op_cost -- --script path/to/script.tjs
//! ```
//!
//! `--corpus` measures one call of the corpus's `vmTarget` after the script's
//! declarations have run. `--script` measures the file's top-level execution,
//! including its compile, because that is the one entry a caller has for a real
//! file. Both modes enable the counters only for the measured run.

use std::hint::black_box;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use tjs::vm::runtime::engine_core::EngineCore;
use tjs::vm::runtime::exec::counters;
use tjs::vm::runtime::retained::RetainedId;
use tjs::vm::runtime::string::TjsString;

/// The function every corpus script declares.
const TARGET: &str = "vmTarget";

/// The name the corpus block is compiled under.
const BLOCK: &str = "op_cost";

/// One script of the corpus.
struct Corpus {
    /// The name `--corpus` takes.
    name: &'static str,
    /// The text the engine compiles and runs.
    source: &'static str,
}

/// The ten scripts the benchmark corpus runs.
const CORPUS: [Corpus; 10] = [
    Corpus {
        name: "arith",
        // Integer and real arithmetic, plus one native call (`Math.floor`).
        source: r#"function vmTarget() {
    var integers = 0;
    var reals = 0.5;
    var floors = 0;
    for (var i = 0; i < 10000; i++) {
        integers = integers + i * 3 - (i % 7);
        reals = reals + i * 0.25;
        floors = floors + Math.floor(i * 0.5);
    }
    return integers + reals + floors;
}"#,
    },
    Corpus {
        name: "compare",
        // The flag rules: `if`, short-circuiting `&&` and `||`, and the four
        // ordering comparisons.
        source: r#"function vmTarget() {
    var hits = 0;
    var misses = 0;
    for (var i = 0; i < 10000; i++) {
        if (i % 3 == 0 && i >= 1000 || i <= 10) {
            hits = hits + 1;
        }
        if (i < 5000 && i != 4000) {
            misses = misses + 1;
        }
        if (i > 9990 || i == 5) {
            misses = misses - 1;
        }
    }
    return hits * 1000 + misses;
}"#,
    },
    Corpus {
        name: "text",
        // One text built per iteration from a number, and two comparisons.
        source: r#"function vmTarget() {
    var hits = 0;
    var text = "";
    for (var i = 0; i < 10000; i++) {
        text = "item" + i;
        if (text == "item5000") { hits = hits + 1; }
        if (text == "item") { hits = hits - 1; }
    }
    return hits;
}"#,
    },
    Corpus {
        name: "array",
        // A literal array filled by index, then read back by index.
        source: r#"function vmTarget() {
    var values = [];
    var total = 0;
    for (var i = 0; i < 10000; i++) {
        values[i] = i * 2;
    }
    for (var j = 0; j < 10000; j++) {
        total = total + values[j];
    }
    return total;
}"#,
    },
    Corpus {
        name: "dictionary",
        // A literal dictionary, one key write and one key read per iteration,
        // over the 256 keys a game's table holds.
        source: r#"function vmTarget() {
    var table = %[];
    var total = 0;
    var key = "";
    for (var i = 0; i < 10000; i++) {
        key = "k" + (i % 256);
        table[key] = i;
        total = total + table[key];
    }
    return total;
}"#,
    },
    Corpus {
        name: "call",
        // One small function called in the loop: the call and the frame it lays
        // out, not the callee's body.
        source: r#"function bump(value) { return value + 1; }
function vmTarget() {
    var total = 0;
    for (var i = 0; i < 10000; i++) {
        total = total + bump(i);
    }
    return total;
}"#,
    },
    Corpus {
        name: "property",
        // A class instance's member written and read, the object built once.
        source: r#"class Node {
    var value;
}
function vmTarget() {
    var node = new Node();
    var total = 0;
    for (var i = 0; i < 10000; i++) {
        node.value = i;
        total = total + node.value;
    }
    return total;
}"#,
    },
    Corpus {
        name: "locals",
        // The same arithmetic the globals row does, in registers.
        source: r#"function vmTarget() {
    var sum = 0;
    var step = 3;
    for (var i = 0; i < 10000; i++) {
        sum = sum + step;
    }
    return sum;
}"#,
    },
    Corpus {
        name: "globals",
        // The locals row's arithmetic on globals, where a read may leave the
        // interpreter.
        source: r#"var globalSum = 0;
var globalStep = 3;
function vmTarget() {
    for (var i = 0; i < 10000; i++) {
        globalSum = globalSum + globalStep;
    }
    return globalSum;
}"#,
    },
    Corpus {
        name: "exception",
        // One protected region per iteration, entered and left by a throw.
        source: r#"function vmTarget() {
    var caught = 0;
    for (var i = 0; i < 10000; i++) {
        try {
            throw "boom";
        } catch (e) {
            caught = caught + 1;
        }
    }
    return caught;
}"#,
    },
];

/// One measured run: its counts, the wall time and the label the table names.
struct Measurement {
    /// What the run executed.
    label: String,
    /// The wall time from the first instruction to the last.
    elapsed: Duration,
    /// The counts in the counter module's index order.
    counts: Vec<(&'static str, u64)>,
}

/// The command's entry point.
fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("op_cost: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Parses the mode, measures once and prints the table.
fn run() -> Result<(), String> {
    let mut arguments = std::env::args().skip(1);
    let mode = arguments.next().ok_or_else(usage)?;
    let measurement = match mode.as_str() {
        "--corpus" => {
            let name = arguments.next().ok_or_else(usage)?;
            no_more(arguments.next())?;
            measure_corpus(&name)?
        }
        "--script" => {
            let path = arguments.next().ok_or_else(usage)?;
            no_more(arguments.next())?;
            measure_script(&path)?
        }
        _ => return Err(usage()),
    };
    report(&measurement);
    report_load();
    Ok(())
}

/// The usage text, with the corpus names.
fn usage() -> String {
    let names: Vec<&str> = CORPUS.iter().map(|item| item.name).collect();
    format!(
        "usage: op_cost --corpus <name> | --script <path>\ncorpora: {}",
        names.join(", ")
    )
}

/// Refuses an argument after the mode's one operand.
fn no_more(extra: Option<String>) -> Result<(), String> {
    match extra {
        Some(extra) => Err(format!("unexpected argument `{extra}`\n{}", usage())),
        None => Ok(()),
    }
}

/// Measures one corpus script's `vmTarget` call.
fn measure_corpus(name: &str) -> Result<Measurement, String> {
    let item = CORPUS
        .iter()
        .find(|item| item.name == name)
        .ok_or_else(|| format!("unknown corpus `{name}`\n{}", usage()))?;
    let core = EngineCore::new();
    core.run(item.source, BLOCK)
        .map_err(|error| format!("the corpus `{}` did not load: {error}", item.name))?;
    let function = target(&core)?;
    let (answer, elapsed) = measured(|| {
        core.call_value(function, &[])
            .map_err(|error| format!("the corpus `{}` did not run: {error}", item.name))
    })?;
    black_box(answer);
    Ok(Measurement {
        label: item.name.to_owned(),
        elapsed,
        counts: counters::snapshot(),
    })
}

/// Measures one script file's top-level execution.
fn measure_script(path: &str) -> Result<Measurement, String> {
    let source = std::fs::read_to_string(path)
        .map_err(|error| format!("{path} is not readable: {error}"))?;
    let core = EngineCore::new();
    let (answer, elapsed) = measured(|| {
        core.run(&source, path)
            .map_err(|error| format!("{path} did not run: {error}"))
    })?;
    black_box(answer);
    Ok(Measurement {
        label: path.to_owned(),
        elapsed,
        counts: counters::snapshot(),
    })
}

/// Runs `work` with the counters enabled and clears them first.
fn measured<T>(work: impl FnOnce() -> Result<T, String>) -> Result<(T, Duration), String> {
    counters::reset();
    counters::enable();
    let started = Instant::now();
    let result = work();
    let elapsed = started.elapsed();
    counters::disable();
    result.map(|value| (value, elapsed))
}

/// The retained `vmTarget` of an engine that has run a corpus script.
fn target(core: &EngineCore) -> Result<RetainedId, String> {
    let global = core.global_object();
    let function = core
        .member_read(global, &TjsString::from(TARGET))
        .map_err(|error| format!("the global was not readable: {error}"))?
        .ok_or_else(|| format!("the global holds no `{TARGET}`"))?;
    Ok(core.retain(function))
}

/// Prints the counts sorted by count, with the wall time and the load average.
fn report(measurement: &Measurement) {
    let total: u128 = measurement
        .counts
        .iter()
        .map(|(_, count)| u128::from(*count))
        .sum();
    let mut rows: Vec<(&str, u64)> = measurement
        .counts
        .iter()
        .filter(|(_, count)| *count > 0)
        .map(|(name, count)| (*name, *count))
        .collect();
    rows.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(right.0)));

    println!("# per-op execution counts: {}", measurement.label);
    println!("# counts are executions of decoded operations; per-op time is not measured");
    println!("op\tcount\tshare");
    for (name, count) in rows {
        let share = share(count, total);
        println!("{name}\t{count}\t{share:.2}%");
    }
    let millis = measurement.elapsed.as_secs_f64() * 1e3;
    let per_op = if total == 0 {
        f64::NAN
    } else {
        measurement.elapsed.as_secs_f64() * 1e9 / total as f64
    };
    println!("# total\t{total}\t100.00%");
    println!("# wall\t{millis:.3} ms");
    println!("# average\t{per_op:.3} ns per executed op (the whole run, not a per-op cost)");
}

/// One count's percentage of the measured total.
fn share(count: u64, total: u128) -> f64 {
    if total == 0 {
        return 0.0;
    }
    count as f64 * 100.0 / total as f64
}

/// The machine's load average, as the kernel reports it.
fn load_average() -> Result<Option<(f64, f64, f64)>, String> {
    let text = match std::fs::read_to_string("/proc/loadavg") {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot read /proc/loadavg: {error}")),
    };
    let mut parts = text.split_whitespace();
    let mut next = |name: &str| -> Result<f64, String> {
        let value = parts
            .next()
            .ok_or_else(|| format!("/proc/loadavg names no {name}"))?;
        value
            .parse()
            .map_err(|_| format!("/proc/loadavg names a {name} that is not a number: {value}"))
    };
    let one = next("one-minute load")?;
    let five = next("five-minute load")?;
    let fifteen = next("fifteen-minute load")?;
    Ok(Some((one, five, fifteen)))
}

/// Prints the load average, or says why there is none.
fn report_load() {
    match load_average() {
        Ok(Some((one, five, fifteen))) => {
            println!("# load average\t{one:.2}\t{five:.2}\t{fifteen:.2}")
        }
        Ok(None) => println!("# load average: the kernel did not report one"),
        Err(error) => eprintln!("the load average: {error}"),
    }
}
