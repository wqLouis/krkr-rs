//! The front end's compile cost, on the Rust entry and on the engine's
//! compile entry, over the same text.
//!
//! The script is decoded once and the same `&str` is handed to both entries.
//! The Rust entry is [`tjs::vm::compile`]; the engine entry is
//! [`tjs::Tjs2Engine::compile_script`], which also adapts the image to the
//! engine's contexts and writes the bytecode container. Neither entry runs
//! the script.
//!
//! The two entries are measured in turn, alternating which one goes first in
//! every repetition, so a slow patch of machine time cannot land on one side.
//! The reported time is the minimum of the repetitions: the first compile of
//! a side pays allocator and page-cache costs, and a minimum is the reading
//! least disturbed by the machine. A side whose maximum divided by its
//! minimum is above [`SPREAD_LIMIT`] is not a measurement, so its ratio is
//! refused rather than printed.
//!
//! The Rust image has no bytecode container of its own. Its output size is
//! the bytes its published areas occupy: the C records and the payloads they
//! point at. The engine's output size is the bytecode file it writes, which
//! also carries the script text and its source positions.
//!
//! ```text
//! front_end <script> [--runs N] [--json]
//! front_end --dir <directory> [--runs N] [--json]
//! front_end [--runs N] [--json] < script
//! ```
//!
//! `--dir` reads every `*.tjs` below the directory, recursively. Each row is
//! measured on its own, and the total is the per-repetition sum over the
//! rows, so its minimum, median and spread describe a whole-directory pass.
//! The geometric mean is over the rows whose ratio was not refused.

use std::fs;
use std::io::Read as _;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use tjs::vm::codegen::ffi::{
    Image, tjs2_codegen_block, tjs2_codegen_context, tjs2_codegen_line, tjs2_codegen_object,
    tjs2_codegen_property, tjs2_codegen_source_pos, tjs2_codegen_value,
};
use tjs::{CompileOptions, Tjs2Engine};

/// The measured repetitions per side when `--runs` is not given.
const DEFAULT_RUNS: usize = 5;

/// The spread above which a side's ratio is refused.
const SPREAD_LIMIT: f64 = 1.5;

/// The directory a failed run's partial bytecode file is removed from.
const SCRATCH_DIRECTORY: &str = "/tmp";

/// The options the command was given.
struct Options {
    /// The script file to measure; `None` reads the standard input.
    source: Option<PathBuf>,
    /// The directory whose `*.tjs` files are measured.
    directory: Option<PathBuf>,
    /// The measured repetitions per side.
    runs: usize,
    /// Whether to print the machine-readable record instead of the table.
    json: bool,
    /// Whether to collect and print front-end phase timings.
    stats: bool,
}

/// One side's measured repetitions and the output it produced.
struct SideRuns {
    /// The wall-clock nanoseconds of every repetition, in run order.
    nanos: Vec<u128>,
    /// The output size of the first repetition.
    output_bytes: usize,
}

impl SideRuns {
    /// An empty side.
    fn new() -> Self {
        Self {
            nanos: Vec::new(),
            output_bytes: 0,
        }
    }

    /// Adds one repetition.
    fn record(&mut self, nanos: u128, output_bytes: usize) -> Result<(), String> {
        if self.nanos.is_empty() {
            self.output_bytes = output_bytes;
        } else if self.output_bytes != output_bytes {
            return Err(format!(
                "the output size changed between repetitions: {} then {output_bytes}",
                self.output_bytes
            ));
        }
        self.nanos.push(nanos);
        Ok(())
    }

    /// The fastest repetition.
    fn min_nanos(&self) -> u128 {
        self.nanos
            .iter()
            .copied()
            .min()
            .expect("every measured side has at least one repetition")
    }

    /// The middle repetition; two middles are averaged.
    fn median_nanos(&self) -> f64 {
        let mut sorted = self.nanos.clone();
        sorted.sort_unstable();
        let middle = sorted.len() / 2;
        if sorted.len().is_multiple_of(2) {
            (sorted[middle - 1] + sorted[middle]) as f64 / 2.0
        } else {
            sorted[middle] as f64
        }
    }

    /// The largest repetition divided by the fastest.
    fn spread(&self) -> f64 {
        let min = self.min_nanos();
        let max = self
            .nanos
            .iter()
            .copied()
            .max()
            .expect("every measured side has at least one repetition");
        if min == 0 {
            f64::INFINITY
        } else {
            max as f64 / min as f64
        }
    }

    /// The fastest repetition in milliseconds.
    fn min_ms(&self) -> f64 {
        self.min_nanos() as f64 / 1_000_000.0
    }

    /// The middle repetition in milliseconds.
    fn median_ms(&self) -> f64 {
        self.median_nanos() / 1_000_000.0
    }

    /// The compile rate of the fastest repetition, in kilobytes per second.
    fn kb_per_second(&self, text_bytes: usize) -> f64 {
        let seconds = self.min_nanos() as f64 / 1_000_000_000.0;
        if seconds == 0.0 {
            f64::INFINITY
        } else {
            text_bytes as f64 / seconds / 1024.0
        }
    }
}

/// One script's measurement.
struct Row {
    /// The script's name in the report.
    name: String,
    /// The decoded text's line count.
    lines: usize,
    /// The decoded text's UTF-8 length.
    text_bytes: usize,
    /// The Rust front end's repetitions.
    rust: SideRuns,
    /// The engine compile entry's repetitions.
    engine: SideRuns,
}

impl Row {
    /// The engine's fastest time divided by the Rust front end's.
    ///
    /// A value above one means the Rust front end is faster.
    fn ratio(&self) -> Option<f64> {
        if self.rust.spread() > SPREAD_LIMIT || self.engine.spread() > SPREAD_LIMIT {
            return None;
        }
        Some(self.engine.min_nanos() as f64 / self.rust.min_nanos() as f64)
    }
}

/// The machine's load average.
#[derive(Clone, Copy)]
struct LoadAverage {
    /// The one-minute average.
    one: f64,
    /// The five-minute average.
    five: f64,
    /// The fifteen-minute average.
    fifteen: f64,
}

/// The compile session: one engine and one scratch output file.
struct Harness {
    /// The measured repetitions per side.
    runs: usize,
    /// The engine the bytecode entry compiles through.
    engine: Tjs2Engine,
    /// The scratch bytecode path.
    output: PathBuf,
    /// The scratch path as the entry receives it.
    output_name: String,
}

impl Harness {
    /// Creates the session.
    fn new(runs: usize) -> Result<Self, String> {
        let engine = Tjs2Engine::new()
            .map_err(|message| format!("cannot create the script engine: {message}"))?;
        let output = Path::new(SCRATCH_DIRECTORY)
            .join(format!("krkr-rs-front-end-{}.tjsb", std::process::id()));
        let output_name = output.to_string_lossy().into_owned();
        Ok(Self {
            runs,
            engine,
            output,
            output_name,
        })
    }

    /// Measures one script on both entries.
    fn measure(&mut self, name: &str, text: &str) -> Result<Row, String> {
        let mut rust = SideRuns::new();
        let mut engine = SideRuns::new();
        for run in 0..self.runs {
            if run.is_multiple_of(2) {
                self.rust_once(name, text, &mut rust)?;
                self.engine_once(name, text, &mut engine)?;
            } else {
                self.engine_once(name, text, &mut engine)?;
                self.rust_once(name, text, &mut rust)?;
            }
        }
        Ok(Row {
            name: name.to_string(),
            lines: text.lines().count(),
            text_bytes: text.len(),
            rust,
            engine,
        })
    }

    /// Compiles one time through the Rust entry.
    fn rust_once(&self, name: &str, text: &str, side: &mut SideRuns) -> Result<(), String> {
        let started = Instant::now();
        let image = tjs::vm::compile(text, name)
            .map_err(|error| format!("{name}: the Rust front end failed: {error}"))?;
        let elapsed = started.elapsed().as_nanos();
        let output_bytes = image_bytes(&image);
        side.record(elapsed, output_bytes)
    }

    /// Compiles one time through the engine's compile entry.
    fn engine_once(&self, name: &str, text: &str, side: &mut SideRuns) -> Result<(), String> {
        let started = Instant::now();
        self.engine
            .compile_script(
                text,
                &self.output_name,
                CompileOptions {
                    isresult: false,
                    outputdebug: false,
                    isexpression: false,
                    name,
                    lineofs: 0,
                },
            )
            .map_err(|error| format!("{name}: the engine compile entry failed: {error}"))?;
        let elapsed = started.elapsed().as_nanos();
        let length = fs::metadata(&self.output)
            .map_err(|error| {
                format!(
                    "cannot read the bytecode size of {}: {error}",
                    self.output.display()
                )
            })?
            .len();
        let output_bytes = usize::try_from(length)
            .map_err(|_| format!("the bytecode size {length} does not fit a usize"))?;
        side.record(elapsed, output_bytes)
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.output)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!(
                "front_end: cannot remove the scratch file {}: {error}",
                self.output.display()
            );
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("front_end: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Reads the options, measures, and reports.
fn run() -> Result<(), String> {
    let options = read_options()?;
    if options.stats {
        tjs::vm::set_compile_stats_enabled(true);
    }
    let before_stats = options.stats.then(tjs::vm::compile_stats);
    let before = load_average()?;
    let mut harness = Harness::new(options.runs)?;
    let mut rows = Vec::new();
    if let Some(directory) = options.directory.as_deref() {
        for (name, path) in script_files(directory)? {
            let text = read_text(&path)?;
            rows.push(harness.measure(&name, &text)?);
        }
    } else {
        let (name, text) = match options.source.as_deref() {
            Some(path) => (path.display().to_string(), read_text(path)?),
            None => ("<stdin>".to_string(), read_stdin()?),
        };
        rows.push(harness.measure(&name, &text)?);
    }
    let after = load_average()?;
    let after_stats = options.stats.then(tjs::vm::compile_stats);
    if options.stats {
        tjs::vm::set_compile_stats_enabled(false);
    }
    let total = total_row(&rows);
    if options.json {
        print_json(&rows, &total, options.runs, before, after);
    } else {
        print_table(&rows, &total, options.runs, before, after);
        if let (Some(b), Some(a)) = (before_stats, after_stats) {
            let total_ms = a.total_ms - b.total_ms;
            let lexer_ms = a.lexer_ms - b.lexer_ms;
            let parser_ms = a.parser_ms - b.parser_ms;
            let generator_ms = a.generator_ms - b.generator_ms;
            let image_ms = a.image_ms - b.image_ms;
            let denom = if total_ms > 0.0 { total_ms } else { 1.0 };
            println!(
                "# phases (sum over {} compiles): total {:.3} ms | lexer {:.3} ms ({:.1}%) | parser {:.3} ms ({:.1}%) | generator {:.3} ms ({:.1}%) | image {:.3} ms ({:.1}%)",
                a.compiles - b.compiles,
                total_ms,
                lexer_ms,
                lexer_ms * 100.0 / denom,
                parser_ms,
                parser_ms * 100.0 / denom,
                generator_ms,
                generator_ms * 100.0 / denom,
                image_ms,
                image_ms * 100.0 / denom,
            );
        }
    }
    Ok(())
}

/// Reads the command line.
fn read_options() -> Result<Options, String> {
    let mut source = None;
    let mut directory = None;
    let mut runs = DEFAULT_RUNS;
    let mut json = false;
    let mut stats = false;
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--runs" => {
                let value = arguments
                    .next()
                    .ok_or_else(|| "--runs needs a number".to_string())?;
                runs = value
                    .parse::<usize>()
                    .map_err(|_| format!("`{value}` is not a number of runs"))?;
            }
            "--dir" => {
                let value = arguments
                    .next()
                    .ok_or_else(|| "--dir needs a directory".to_string())?;
                directory = Some(PathBuf::from(value));
            }
            "--json" => json = true,
            "--stats" => stats = true,
            "--help" | "-h" => {
                print_usage();
                std::process::exit(0);
            }
            other if other.starts_with('-') => {
                return Err(format!("`{other}` is not an option"));
            }
            other => {
                if source.is_some() {
                    return Err("only one script path can be given".to_string());
                }
                source = Some(PathBuf::from(other));
            }
        }
    }
    if source.is_some() && directory.is_some() {
        return Err("a script path and --dir cannot be given together".to_string());
    }
    if runs == 0 {
        return Err("--runs must be at least 1".to_string());
    }
    Ok(Options {
        source,
        directory,
        runs,
        json,
        stats,
    })
}

/// Prints the usage text.
fn print_usage() {
    println!(
        "front_end <script> [--runs N] [--json] [--stats]\n\
         front_end --dir <directory> [--runs N] [--json] [--stats]\n\
         front_end [--runs N] [--json] [--stats] < script\n\
         \n\
         --runs N   the measured repetitions per side (default {DEFAULT_RUNS})\n\
         --dir      compile every *.tjs below the directory, recursively\n\
         --json     print the machine-readable record instead of the table\n\
         --stats    print phase timings (lexer, parser, generator, image)"
    );
}

/// Reads a script file and decodes it to UTF-8.
fn read_text(path: &Path) -> Result<String, String> {
    let bytes =
        fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    decode_text(&bytes, &path.display().to_string())
}

/// Reads a script from the standard input and decodes it to UTF-8.
fn read_stdin() -> Result<String, String> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .lock()
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read the standard input: {error}"))?;
    decode_text(&bytes, "the standard input")
}

/// Decodes UTF-8, UTF-16LE and UTF-16BE text, with or without a BOM.
///
/// The decoded text is the one both compile entries receive, so the
/// entries always compile the same script whatever the file's storage
/// encoding is.
fn decode_text(bytes: &[u8], what: &str) -> Result<String, String> {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8(rest.to_vec())
            .map_err(|error| format!("{what} is not valid UTF-8: {error}"));
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16(rest, true, what);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16(rest, false, what);
    }
    if bytes.contains(&0) {
        return match utf16_order(bytes) {
            Some(little_endian) => decode_utf16(bytes, little_endian, what),
            None => Err(format!(
                "{what} holds zero bytes but is neither UTF-16LE nor UTF-16BE"
            )),
        };
    }
    String::from_utf8(bytes.to_vec())
        .map_err(|error| format!("{what} is neither UTF-8 nor UTF-16: {error}"))
}

/// Whether a BOM-less byte string is UTF-16LE or UTF-16BE.
fn utf16_order(bytes: &[u8]) -> Option<bool> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut zero_even = 0usize;
    let mut zero_odd = 0usize;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == 0 {
            if index.is_multiple_of(2) {
                zero_even += 1;
            } else {
                zero_odd += 1;
            }
        }
    }
    // ASCII in UTF-16LE puts its zero in the high half (odd positions);
    // UTF-16BE puts it in the low half (even positions).
    if zero_odd > zero_even && zero_odd * 4 >= bytes.len() {
        Some(true)
    } else if zero_even > zero_odd && zero_even * 4 >= bytes.len() {
        Some(false)
    } else {
        None
    }
}

/// Decodes UTF-16 bytes in the given byte order.
fn decode_utf16(bytes: &[u8], little_endian: bool, what: &str) -> Result<String, String> {
    if !bytes.len().is_multiple_of(2) {
        return Err(format!("{what} is UTF-16 but has an odd number of bytes"));
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes(*pair)
            } else {
                u16::from_be_bytes(*pair)
            }
        })
        .collect();
    String::from_utf16(&units).map_err(|error| format!("{what} is not valid UTF-16 text: {error}"))
}

/// The `.tjs` files below a directory, with their relative names.
fn script_files(root: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    if !root.is_dir() {
        return Err(format!("{} is not a directory", root.display()));
    }
    let mut files = Vec::new();
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        let entries = fs::read_dir(&directory)
            .map_err(|error| format!("cannot read {}: {error}", directory.display()))?;
        let mut entries: Vec<_> = entries
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot read {}: {error}", directory.display()))?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let file_type = entry
                .file_type()
                .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
            if file_type.is_dir() {
                directories.push(path);
            } else if file_type.is_file()
                && path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("tjs"))
            {
                let relative = path.strip_prefix(root).map_err(|error| {
                    format!(
                        "{} is not below {}: {error}",
                        path.display(),
                        root.display()
                    )
                })?;
                files.push((relative.to_string_lossy().replace('\\', "/"), path));
            }
        }
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    if files.is_empty() {
        return Err(format!("no *.tjs files below {}", root.display()));
    }
    Ok(files)
}

/// The bytes the image's published areas occupy.
///
/// The image has no bytecode writer, so this counts its C records and the
/// payloads those records point at; the parser's tree is not part of the
/// published image.
fn image_bytes(image: &Image) -> usize {
    let mut bytes = size_of::<tjs2_codegen_block>();
    bytes += size_of::<tjs2_codegen_context>() * image.contexts.len();
    bytes += size_of::<tjs2_codegen_value>() * image.constants.len();
    bytes += size_of::<tjs2_codegen_source_pos>() * image.labels.len();
    bytes += size_of::<tjs2_codegen_line>() * image.lines.len();
    bytes += size_of::<tjs2_codegen_object>() * image.objects.len();
    bytes += size_of::<tjs2_codegen_property>() * image.properties.len();
    bytes += size_of::<u16>() * image.strings.len();
    bytes += image.octets.len();
    bytes += size_of::<u16>() * image.names.len();
    bytes += size_of::<tjs2_codegen_value>() * image.object_values.len();
    bytes += size_of::<tjs2_codegen_value>() * image.object_keys.len();
    bytes
}

/// The per-repetition sum of every row.
fn total_row(rows: &[Row]) -> Row {
    let runs = rows
        .first()
        .map_or(0, |row| row.rust.nanos.len().min(row.engine.nanos.len()));
    let mut rust = SideRuns::new();
    let mut engine = SideRuns::new();
    rust.nanos = vec![0; runs];
    engine.nanos = vec![0; runs];
    for row in rows {
        for (sum, nanos) in rust.nanos.iter_mut().zip(&row.rust.nanos) {
            *sum += nanos;
        }
        for (sum, nanos) in engine.nanos.iter_mut().zip(&row.engine.nanos) {
            *sum += nanos;
        }
        rust.output_bytes += row.rust.output_bytes;
        engine.output_bytes += row.engine.output_bytes;
    }
    Row {
        name: "total".to_string(),
        lines: rows.iter().map(|row| row.lines).sum(),
        text_bytes: rows.iter().map(|row| row.text_bytes).sum(),
        rust,
        engine,
    }
}

/// The geometric mean of the rows whose ratio was not refused.
fn geomean(rows: &[Row]) -> Option<(f64, usize)> {
    let mut sum = 0.0;
    let mut count = 0;
    for row in rows {
        if let Some(ratio) = row.ratio() {
            sum += ratio.ln();
            count += 1;
        }
    }
    if count == 0 {
        None
    } else {
        Some(((sum / count as f64).exp(), count))
    }
}

/// Reads the one-minute, five-minute and fifteen-minute load averages.
fn load_average() -> Result<LoadAverage, String> {
    let text = fs::read_to_string("/proc/loadavg")
        .map_err(|error| format!("cannot read /proc/loadavg: {error}"))?;
    let mut fields = text.split_whitespace();
    let mut next = |name: &str| -> Result<f64, String> {
        let value = fields
            .next()
            .ok_or_else(|| format!("/proc/loadavg names no {name} average"))?;
        value
            .parse::<f64>()
            .map_err(|_| format!("/proc/loadavg names a {name} average that is not a number"))
    };
    Ok(LoadAverage {
        one: next("one-minute")?,
        five: next("five-minute")?,
        fifteen: next("fifteen-minute")?,
    })
}

/// Prints the human-readable table and the side summaries.
fn print_table(rows: &[Row], total: &Row, runs: usize, before: LoadAverage, after: LoadAverage) {
    println!(
        "# front end compile: {} row(s), {} lines, {} text bytes, runs={runs}",
        rows.len(),
        total.lines,
        total.text_bytes
    );
    print_load("# load average before", before);
    println!("name\tlines\trust_ms\tengine_ms\tratio\trust_bytes\tengine_bytes");
    for row in rows {
        println!(
            "{}\t{}\t{:.3}\t{:.3}\t{}\t{}\t{}",
            row.name,
            row.lines,
            row.rust.min_ms(),
            row.engine.min_ms(),
            ratio_text(row),
            row.rust.output_bytes,
            row.engine.output_bytes
        );
    }
    if rows.len() > 1 {
        println!(
            "{}\t{}\t{:.3}\t{:.3}\t{}\t{}\t{}",
            total.name,
            total.lines,
            total.rust.min_ms(),
            total.engine.min_ms(),
            ratio_text(total),
            total.rust.output_bytes,
            total.engine.output_bytes
        );
    }
    println!();
    print_side("rust", &total.rust, total.text_bytes);
    print_side("engine", &total.engine, total.text_bytes);
    if let Some((mean, count)) = geomean(rows) {
        println!(
            "# geometric mean ratio: {mean:.3}x over {count} row(s) (engine/rust; above one means the Rust front end is faster)"
        );
    } else {
        println!("# geometric mean ratio: refused for every row");
    }
    if let Some(ratio) = total.ratio() {
        println!(
            "# total ratio: {ratio:.3}x (engine/rust; above one means the Rust front end is faster)"
        );
    } else {
        println!(
            "# total ratio: refused (rust spread {:.3}, engine spread {:.3}; limit {SPREAD_LIMIT:.1})",
            total.rust.spread(),
            total.engine.spread()
        );
    }
    print_load("# load average after", after);
}

/// Prints one side's summary.
fn print_side(name: &str, side: &SideRuns, text_bytes: usize) {
    println!(
        "# {name}: min {:.3} ms, median {:.3} ms, spread {:.3}, {:.1} KB/s, {} output bytes",
        side.min_ms(),
        side.median_ms(),
        side.spread(),
        side.kb_per_second(text_bytes),
        side.output_bytes
    );
}

/// The table's ratio cell.
fn ratio_text(row: &Row) -> String {
    match row.ratio() {
        Some(ratio) => format!("{ratio:.3}"),
        None => "--".to_string(),
    }
}

/// Prints a load average.
fn print_load(label: &str, load: LoadAverage) {
    println!(
        "{label}: {:.2} {:.2} {:.2}",
        load.one, load.five, load.fifteen
    );
}

/// Prints the machine-readable record.
fn print_json(rows: &[Row], total: &Row, runs: usize, before: LoadAverage, after: LoadAverage) {
    let mut out = String::new();
    out.push_str("{\n  \"schema\": 1,\n");
    out.push_str(&format!("  \"runs\": {runs},\n"));
    out.push_str(&format!("  \"spread_limit\": {SPREAD_LIMIT},\n"));
    out.push_str("  \"load_before\": ");
    push_load(&mut out, before);
    out.push_str(",\n  \"load_after\": ");
    push_load(&mut out, after);
    out.push_str(",\n  \"rows\": [\n");
    for (index, row) in rows.iter().enumerate() {
        out.push_str("    ");
        push_row(&mut out, row);
        if index + 1 != rows.len() {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str("  ],\n  \"total\": ");
    push_row(&mut out, total);
    out.push_str(",\n  \"geomean_ratio\": ");
    match geomean(rows) {
        Some((mean, count)) => {
            out.push_str(&format!("{mean:.6},\n  \"geomean_rows\": {count}\n"));
        }
        None => {
            out.push_str("null,\n  \"geomean_rows\": 0\n");
        }
    }
    out.push_str("}\n");
    print!("{out}");
}

/// Pushes one JSON row.
fn push_row(out: &mut String, row: &Row) {
    out.push_str("{\"name\": ");
    push_json_string(out, &row.name);
    out.push_str(&format!(
        ", \"lines\": {}, \"text_bytes\": {}, \
         \"rust_min_ms\": {:.6}, \"rust_median_ms\": {:.6}, \
         \"rust_spread\": {:.6}, \"rust_kb_s\": {:.3}, \
         \"rust_output_bytes\": {}, \
         \"engine_min_ms\": {:.6}, \"engine_median_ms\": {:.6}, \
         \"engine_spread\": {:.6}, \"engine_kb_s\": {:.3}, \
         \"engine_output_bytes\": {}, \"ratio\": ",
        row.lines,
        row.text_bytes,
        row.rust.min_ms(),
        row.rust.median_ms(),
        row.rust.spread(),
        row.rust.kb_per_second(row.text_bytes),
        row.rust.output_bytes,
        row.engine.min_ms(),
        row.engine.median_ms(),
        row.engine.spread(),
        row.engine.kb_per_second(row.text_bytes),
        row.engine.output_bytes,
    ));
    match row.ratio() {
        Some(ratio) => out.push_str(&format!("{ratio:.6}")),
        None => out.push_str("null"),
    }
    out.push('}');
}

/// Pushes a load average as a JSON object.
fn push_load(out: &mut String, load: LoadAverage) {
    out.push_str(&format!(
        "{{\"one\": {:.2}, \"five\": {:.2}, \"fifteen\": {:.2}}}",
        load.one, load.five, load.fifteen
    ));
}

/// Pushes a string as a JSON string.
fn push_json_string(out: &mut String, text: &str) {
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            character if character < ' ' => {
                out.push_str(&format!("\\u{:04x}", u32::from(character)));
            }
            character => out.push(character),
        }
    }
    out.push('"');
}
