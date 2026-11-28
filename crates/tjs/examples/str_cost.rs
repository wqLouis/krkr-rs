//! What one string operation costs, timed in isolation.
//!
//! One row per operation and corpus entry: the operation's name, the input's
//! size in UTF-8 bytes, its nanoseconds per operation and its nanoseconds per
//! byte. The byte column is what tells a fixed cost — an allocation, a member
//! table's probe — from a cost that walks the text: a build, a comparison, a
//! hash, a search. An operation whose nanoseconds do not grow with the input
//! is not worth a wider instruction; an operation at a few nanoseconds per
//! byte is.
//!
//! # The corpus
//!
//! The empty text, a one-byte text, an eight-byte text, a sixty-four-byte
//! text, a one-kilobyte text, a seven-character text outside the ASCII range
//! and a sixty-three-byte one, and for each a second text of the same
//! code-unit count whose last unit differs — the pair an equality test has to
//! read to the end to tell apart.
//!
//! # The rows
//!
//! Every row goes through the public surface a script reaches: the value's own
//! constructors and comparisons, the member table's lookup, and each text
//! member through [`StringMember::call`], which is the call the interpreter
//! makes. Two rows time a shape rather than a member — the hashing loop on its
//! own, and a comparison that encodes its right side — and their names say so.
//!
//! # Reading the table
//!
//! A row is the best of [`PASSES`] passes after one discarded warm-up, because
//! the best pass is the one least disturbed by another process. The clock is
//! read outside the loop, the inputs go through [`black_box`], and every row
//! feeds a checksum so the work cannot be folded away; the checksums are
//! printed at the end, and a run whose checksum differs from another run's is
//! not comparable with it. The load average is printed last: a number taken
//! above about two is noise.
//!
//! # The command
//!
//! ```sh
//! cargo run --release -p tjs --example str_cost
//! ```

use std::cmp::Ordering;
use std::hint::black_box;
use std::mem::size_of;
use std::time::Instant;

use tjs::vm::runtime::hash::HashTable;
use tjs::vm::runtime::natives::string::{StringError, StringMember};
use tjs::vm::runtime::number::{self, Number};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::Variant;

/// The measured passes per row; the best one is printed.
const PASSES: u32 = 3;

/// The operations one row runs, before the input's length divides them down.
const BASE_ITERATIONS: u64 = 4_000_000;

/// The fewest operations a row runs, so a long input still runs a pass the
/// clock can time.
const LEAST_ITERATIONS: u64 = 2_000;

/// The most operations a row runs, so a short input does not run for a second.
const MOST_ITERATIONS: u64 = 2_000_000;

/// The operations a conversion row runs, which do not depend on the input.
const CONVERSION_ITERATIONS: u64 = 1_000_000;

/// One entry of the corpus.
struct Sample {
    /// The entry's name in the table.
    label: &'static str,
    /// The text the rows read.
    text: TjsString,
    /// The UTF-8 text, which is the input of the `&str` rows.
    source: String,
    /// A second value of the same text, built separately, for the equality
    /// row that compares two equal values.
    twin: TjsString,
    /// A text of the same code-unit count whose last unit differs, so an
    /// equality test has to read every unit to tell them apart.
    other: TjsString,
    /// The UTF-8 text of [`Sample::other`].
    other_source: String,
}

impl Sample {
    /// The entry built from `source`.
    fn new(label: &'static str, source: String) -> Self {
        let text = TjsString::from(source.as_str());
        let twin = TjsString::from(source.as_str());
        let other_source = tail_changed(&source);
        let other = TjsString::from(other_source.as_str());
        Self {
            label,
            text,
            source,
            twin,
            other,
            other_source,
        }
    }

    /// The input's size in UTF-8 bytes.
    fn bytes(&self) -> usize {
        self.source.len()
    }

    /// The operations one row over this entry runs.
    fn iterations(&self) -> u64 {
        (BASE_ITERATIONS / (self.bytes() as u64 + 1)).clamp(LEAST_ITERATIONS, MOST_ITERATIONS)
    }
}

/// `source` with its last character turned into one the corpus does not write,
/// so the answer has the source's code-unit count and differs in one unit.
fn tail_changed(source: &str) -> String {
    let mut characters: Vec<char> = source.chars().collect();
    match characters.pop() {
        Some(last) => characters.push(if last == '~' { '#' } else { '~' }),
        None => characters.push('~'),
    }
    characters.into_iter().collect()
}

/// The corpus: one entry per length and one per script, each with the pair an
/// equality row needs.
fn corpus() -> Vec<Sample> {
    vec![
        Sample::new("empty", String::new()),
        Sample::new("ascii-1", String::from("a")),
        Sample::new("ascii-8", String::from("abcd1234")),
        Sample::new(
            "ascii-64",
            repeated("the quick brown fox jumps over the lazy dog. ", 64),
        ),
        Sample::new(
            "ascii-1024",
            repeated("the quick brown fox jumps over the lazy dog. ", 1024),
        ),
        Sample::new("cjk-7", String::from("日本語の文字列")),
        Sample::new("cjk-63", repeated("日本語の文字列", 63)),
    ]
}

/// As many whole characters of `pattern`, repeated, as fit inside `bytes`.
fn repeated(pattern: &str, bytes: usize) -> String {
    let mut text = String::new();
    for character in pattern.chars().cycle() {
        if text.len() + character.len_utf8() > bytes {
            break;
        }
        text.push(character);
    }
    text
}

/// Times `operation` over `iterations` calls and prints its row, answering the
/// checksum the row fed.
///
/// `sample` names the corpus entry and `bytes` is its size, which the
/// nanoseconds per byte divides by; a row whose input has no bytes prints a
/// dash there, because a per-byte cost of nothing is not a number.
fn row(
    operation: &str,
    sample: &str,
    bytes: usize,
    iterations: u64,
    mut operation_body: impl FnMut() -> u64,
) -> u64 {
    // one discarded warm-up, so the row's own code and its data are in cache
    let mut warm = 0u64;
    for _ in 0..(iterations / 8).max(1) {
        warm = warm.wrapping_mul(31).wrapping_add(operation_body());
    }

    let mut best = u64::MAX;
    let mut checksum = 0u64;
    for _ in 0..PASSES {
        let start = Instant::now();
        let mut pass = 0u64;
        for _ in 0..iterations {
            pass = pass.wrapping_mul(31).wrapping_add(operation_body());
        }
        // a pass of a few seconds still fits the 64-bit nanoseconds
        let ns = start.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
        if ns < best {
            best = ns;
            checksum = pass.wrapping_add(warm);
        }
    }

    let ns_per_operation = best as f64 / iterations as f64;
    let per_byte = if bytes == 0 {
        String::from("-")
    } else {
        format!("{:.3}", ns_per_operation / bytes as f64)
    };
    println!("{operation:<28} {sample:<11} {ns_per_operation:>10.2} {per_byte:>8}");
    checksum
}

/// The header of a table.
fn print_header() {
    println!(
        "{:<28} {:<11} {:>10} {:>8}",
        "operation", "input", "ns/op", "ns/byte"
    );
}

/// The member hash of a sequence of code units, written here so the hashing
/// loop is timed on its own rather than as part of a build.
///
/// The value is the one a value carries, and nothing in the table reads it:
/// the row exists to say what the loop costs per code unit, which is what a
/// value pays when it is built.
fn hash_loop(units: &[u16]) -> u32 {
    if units.is_empty() {
        return 0;
    }
    let mut hash: u32 = 0;
    for &unit in units {
        hash = hash.wrapping_add(u32::from(unit));
        hash = hash.wrapping_add(hash.wrapping_shl(10));
        hash ^= hash >> 6;
    }
    hash = hash.wrapping_add(hash.wrapping_shl(3));
    hash ^= hash >> 11;
    hash = hash.wrapping_add(hash.wrapping_shl(15));
    if hash == 0 { u32::MAX } else { hash }
}

/// Times every text operation over every corpus entry.
fn string_rows(checksum: &mut u64) {
    let samples = corpus();
    let mut table: HashTable<TjsString, u64> = HashTable::new();
    for (index, sample) in samples.iter().enumerate() {
        let replaced = table.insert(sample.text.clone(), index as u64);
        assert!(replaced.is_none(), "a fresh table holds no entry");
    }

    println!(
        "sizes: TjsString {} B, Variant {} B, Result<Variant, StringError> {} B",
        size_of::<TjsString>(),
        size_of::<Variant>(),
        size_of::<Result<Variant, StringError>>()
    );
    print_header();
    for sample in &samples {
        let iterations = sample.iterations();
        let bytes = sample.bytes();
        let name = sample.label;
        let text = &sample.text;
        let units = text.as_utf16();
        let source = sample.source.as_str();
        let other_source = sample.other_source.as_str();

        let build_from_str = || TjsString::from(black_box(source)).len() as u64;
        let build_from_units = || TjsString::from(black_box(units)).len() as u64;
        let build_from_vec = || {
            let owned = black_box(units.to_vec());
            TjsString::from(owned).len() as u64
        };
        let twin = &sample.twin;
        let eq_equal = || u64::from(black_box(text) == black_box(twin));
        let other = &sample.other;
        let eq_common_prefix = || u64::from(black_box(text) == black_box(other));
        let eq_str = || u64::from(black_box(text).eq_str(black_box(source)));
        let eq_str_miss = || u64::from(black_box(text).eq_str(black_box(other_source)));
        let eq_encode_utf16 =
            || u64::from(black_box(units).iter().copied().eq(source.encode_utf16()));
        let compare = || match black_box(text).cmp(black_box(other)) {
            Ordering::Less => 1,
            Ordering::Equal => 2,
            Ordering::Greater => 3,
        };
        let member_hash = || u64::from(black_box(text).member_hash());
        let hash_units = || u64::from(hash_loop(black_box(units)));
        let concat = || {
            let joined = black_box(text).concat(black_box(twin));
            joined.len() as u64
        };
        let table_get = || u64::from(table.get(black_box(text)).is_some());
        let char_at = || {
            let parameters = [Variant::Integer(0)];
            match StringMember::CharAt.call(black_box(text), &parameters) {
                Ok(Variant::String(one)) => one.len() as u64,
                _ => 0,
            }
        };
        let substring = || {
            let parameters = [Variant::Integer(1)];
            match StringMember::Substring.call(black_box(text), &parameters) {
                Ok(Variant::String(part)) => part.len() as u64,
                _ => 0,
            }
        };
        let tail = TjsString::from(&units[text.len().saturating_sub(4)..]);
        let index_of_present = || {
            let parameters = [Variant::String(tail.clone())];
            match StringMember::IndexOf.call(black_box(text), &parameters) {
                Ok(Variant::Integer(position)) => position.unsigned_abs(),
                _ => 0,
            }
        };
        let absent = TjsString::from(&[1, 2, 3, 4][..]);
        let index_of_absent = || {
            let parameters = [Variant::String(absent.clone())];
            match StringMember::IndexOf.call(black_box(text), &parameters) {
                Ok(Variant::Integer(position)) => position.unsigned_abs(),
                _ => 0,
            }
        };
        let trim = || match StringMember::Trim.call(black_box(text), &[]) {
            Ok(Variant::String(trimmed)) => trimmed.len() as u64,
            _ => 0,
        };
        let to_upper_case = || match StringMember::ToUpperCase.call(black_box(text), &[]) {
            Ok(Variant::String(folded)) => folded.len() as u64,
            _ => 0,
        };
        let escape = || black_box(text).escape_c().len() as u64;

        *checksum ^= row("build &str", name, bytes, iterations, build_from_str);
        *checksum ^= row("build &[u16]", name, bytes, iterations, build_from_units);
        *checksum ^= row("build Vec<u16>", name, bytes, iterations, build_from_vec);
        *checksum ^= row("eq equal", name, bytes, iterations, eq_equal);
        *checksum ^= row(
            "eq common prefix",
            name,
            bytes,
            iterations,
            eq_common_prefix,
        );
        *checksum ^= row("eq &str (member name)", name, bytes, iterations, eq_str);
        *checksum ^= row("eq &str (last unit)", name, bytes, iterations, eq_str_miss);
        *checksum ^= row(
            "eq units against UTF-16",
            name,
            bytes,
            iterations,
            eq_encode_utf16,
        );
        *checksum ^= row("cmp", name, bytes, iterations, compare);
        *checksum ^= row("member_hash (cached)", name, bytes, iterations, member_hash);
        *checksum ^= row("hash loop alone", name, bytes, iterations, hash_units);
        *checksum ^= row("concat", name, bytes, iterations, concat);
        *checksum ^= row("table get", name, bytes, iterations, table_get);
        *checksum ^= row("charAt(0)", name, bytes, iterations, char_at);
        *checksum ^= row("substring(1)", name, bytes, iterations, substring);
        *checksum ^= row(
            "indexOf (last four)",
            name,
            bytes,
            iterations,
            index_of_present,
        );
        *checksum ^= row("indexOf (absent)", name, bytes, iterations, index_of_absent);
        *checksum ^= row("trim", name, bytes, iterations, trim);
        *checksum ^= row("toUpperCase", name, bytes, iterations, to_upper_case);
        *checksum ^= row("escape", name, bytes, iterations, escape);
        println!();
    }

    println!();
    let members = [
        StringMember::CharAt,
        StringMember::IndexOf,
        StringMember::Sprintf,
        StringMember::Repeat,
    ];
    for member in members {
        let arity = || u64::from(member.arity().accepts(0));
        *checksum ^= row(
            "member arity",
            member.name(),
            member.name().len(),
            CONVERSION_ITERATIONS,
            arity,
        );
    }
    for member in ["indexOf", "substring", "sprintf", "noSuchMember"] {
        let name = TjsString::from(member);
        let lookup = || StringMember::lookup(black_box(&name)).map_or(0, |found| found as u64 + 1);
        *checksum ^= row(
            "member lookup",
            member,
            member.len(),
            CONVERSION_ITERATIONS,
            lookup,
        );
    }
    println!();
}

/// Times the text operations a script's loop runs, in the shape the loop
/// meets them: one number built into a text, one text joined onto a text, and
/// two texts compared.
fn script_rows(checksum: &mut u64) {
    print_header();
    let item = Variant::String(TjsString::from("item"));
    let number = Variant::Integer(1234);
    let concatenate = || match item.add(black_box(&number)) {
        Ok(Variant::String(text)) => text.len() as u64,
        _ => 0,
    };
    *checksum ^= row(
        "text + integer",
        "1234",
        4,
        CONVERSION_ITERATIONS,
        concatenate,
    );

    let integer = Variant::Integer(1234);
    let to_text = || match integer.to_string() {
        Ok(text) => text.len() as u64,
        Err(error) => panic!("an integer does not convert to text: {error:?}"),
    };
    *checksum ^= row("integer to text", "1234", 4, CONVERSION_ITERATIONS, to_text);

    let left = Variant::String(TjsString::from("item5000"));
    let same = Variant::String(TjsString::from("item5000"));
    let equals = || u64::from(left.equals(black_box(&same)));
    *checksum ^= row(
        "text equals text",
        "item5000",
        8,
        CONVERSION_ITERATIONS,
        equals,
    );
    let other = Variant::String(TjsString::from("item5001"));
    let unequal = || u64::from(left.equals(black_box(&other)));
    let format = TjsString::from("line %d of %s at %5.2f");
    let parameters = [
        Variant::Integer(42),
        Variant::String(TjsString::from("item")),
        Variant::Real(1.5),
    ];
    let sprintf = || match StringMember::Sprintf.call(black_box(&format), black_box(&parameters)) {
        Ok(Variant::String(text)) => text.len() as u64,
        _ => 0,
    };
    *checksum ^= row("sprintf", "line %d of", 30, CONVERSION_ITERATIONS, sprintf);
    *checksum ^= row(
        "text equals other",
        "item5001",
        8,
        CONVERSION_ITERATIONS,
        unequal,
    );
    println!();
}

/// Times the number conversions a text and a number meet at.
fn number_rows(checksum: &mut u64) {
    print_header();
    let texts: [(&str, &str); 5] = [
        ("one digit", "7"),
        ("integer", "12345"),
        ("real", "1.5e3"),
        ("fifteen digits", "123456789012345"),
        (
            "sixty digits",
            "123456789012345678901234567890123456789012345678901234567890",
        ),
    ];
    for (label, text) in texts {
        let units: Vec<u16> = text.encode_utf16().collect();
        let parse = || match number::parse(black_box(&units)) {
            Ok(parsed) => parsed.consumed as u64 + 1,
            Err(error) => panic!("a number does not parse: {error:?}"),
        };
        *checksum ^= row(
            "number parse",
            label,
            text.len(),
            CONVERSION_ITERATIONS,
            parse,
        );
    }
    let values: [(&str, Number); 6] = [
        ("Integer(1234567890)", Number::Integer(1_234_567_890)),
        ("Real(0.5)", Number::Real(0.5)),
        ("Real(1/3)", Number::Real(1.0 / 3.0)),
        ("Real(1e20)", Number::Real(1e20)),
        ("Real(-0.0)", Number::Real(-0.0)),
        ("Real(NaN)", Number::Real(f64::NAN)),
    ];
    for (label, value) in values {
        let bytes = value.to_string().len();
        let to_text = || black_box(&value).to_string().len() as u64;
        let to_value_text = || TjsString::from(black_box(&value)).len() as u64;
        *checksum ^= row(
            "number to text",
            label,
            bytes,
            CONVERSION_ITERATIONS,
            to_text,
        );
        *checksum ^= row(
            "number to value text",
            label,
            bytes,
            CONVERSION_ITERATIONS,
            to_value_text,
        );
    }
}

/// The machine's load average, as the three numbers the kernel reports.
fn load_average() -> String {
    match std::fs::read_to_string("/proc/loadavg") {
        Ok(text) => {
            let mut parts = text.split_whitespace();
            let one = parts.next().map_or("?", |part| part);
            let five = parts.next().map_or("?", |part| part);
            let fifteen = parts.next().map_or("?", |part| part);
            format!("{one} {five} {fifteen}")
        }
        Err(error) => format!("unreadable: {error}"),
    }
}

fn main() {
    println!("string operations, timed in isolation: nanoseconds per operation");
    println!("best of {PASSES} measured passes after one discarded warm-up; release build only");
    println!();
    let mut checksum = 0u64;
    string_rows(&mut checksum);
    script_rows(&mut checksum);
    number_rows(&mut checksum);
    println!();
    println!("checksum {checksum:#018x}");
    println!("load average {}", load_average());
}
