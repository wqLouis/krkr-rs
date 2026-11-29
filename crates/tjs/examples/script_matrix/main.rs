//! The script matrix: every case of the corpus run through both executors.
//!
//! Each case under the corpus directory is one small script that leaves its
//! answer in `out`; the matrix runs the same text through the Rust executor and
//! through the compiled engine's own entry and compares what came back. The
//! report names every case `SAME`, `DIVERGE`, `ERROR-ONE-SIDE` or
//! `UNANSWERED`, and every outcome it prints carries the executor that
//! produced it.
//!
//! ```sh
//! cargo run -p tjs --example script_matrix
//! cargo run -p tjs --example script_matrix -- --only arrays
//! cargo run -p tjs --example script_matrix -- --json
//! cargo run -p tjs --example script_matrix -- --dump --only operators/add_int
//! ```
//!
//! `--dump` prints the script a case runs as — the reporter included — so a
//! divergence can be reproduced by hand in an unmodified scope.
//!
//! `--baseline <path>` writes the record of every case that is not `SAME`,
//! which is the file `crates/tjs/tests/script_matrix.rs` compares the live run
//! with. Writing it is deliberate: a fixed difference and a new one are both a
//! review.
//!
//! The exit status is 1 when any case diverges, raises on one side only, or
//! leaves no answer. A corpus that runs no case is an error, not a pass.

mod matrix;

use std::path::PathBuf;
use std::process::ExitCode;

use matrix::{Case, Run, Sides, Status};

fn main() -> ExitCode {
    let options = match Options::parse() {
        Ok(options) => options,
        Err(message) => {
            eprintln!("script_matrix: {message}");
            return ExitCode::FAILURE;
        }
    };
    let cases = match matrix::load_corpus(&options.corpus) {
        Ok(cases) => cases,
        Err(message) => {
            eprintln!("script_matrix: {message}");
            return ExitCode::FAILURE;
        }
    };
    let selected: Vec<Case> = cases
        .into_iter()
        .filter(|case| options.selects(case))
        .collect();
    if selected.is_empty() {
        eprintln!(
            "script_matrix: no case under {} matched the filter",
            options.corpus.display()
        );
        return ExitCode::FAILURE;
    }
    if options.dump {
        for case in &selected {
            println!("===== {} =====", case.name);
            println!("{}", matrix::script_for(case));
        }
        return ExitCode::SUCCESS;
    }
    let runs = matrix::run_all(&selected, options.sides);
    if let Some(path) = &options.baseline {
        match std::fs::write(path, matrix::baseline(&runs)) {
            Ok(()) => println!(
                "wrote {} ({} case(s) not SAME)",
                path.display(),
                differing(&runs)
            ),
            Err(error) => {
                eprintln!("script_matrix: {} is not writable: {error}", path.display());
                return ExitCode::FAILURE;
            }
        }
        return ExitCode::SUCCESS;
    }
    if options.json {
        println!("{}", matrix::json(&runs));
    } else {
        report(&runs, &options);
    }
    if differing(&runs) == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// The number of runs that are not `SAME`.
fn differing(runs: &[Run]) -> usize {
    matrix::tally(runs).0.differ()
}

/// Prints the report: the cases that need attention, then the counts.
fn report(runs: &[Run], options: &Options) {
    for run in runs {
        if run.status == Status::Same && !options.all {
            continue;
        }
        println!("{}", matrix::line(run));
    }
    let (whole, areas) = matrix::tally(runs);
    println!();
    for (area, counts) in &areas {
        let name = if area.is_empty() {
            "(root)"
        } else {
            area.as_str()
        };
        println!(
            "  {name:14} {} case(s): {} same, {} diverge, {} error-one-side, {} unanswered",
            counts.cases,
            counts.same,
            counts.diverge,
            counts.error_only_one_side,
            counts.unanswered
        );
    }
    println!(
        "{} case(s): {} same, {} diverge, {} error-one-side, {} unanswered (rust=rust vs engine=cpp)",
        whole.cases, whole.same, whole.diverge, whole.error_only_one_side, whole.unanswered
    );
}

/// The command line.
struct Options {
    /// The corpus directory.
    corpus: PathBuf,
    /// Substrings a case's name must hold; empty means every case.
    only: Vec<String>,
    /// Print every case's outcome, `SAME` included.
    all: bool,
    /// Print the matrix as JSON.
    json: bool,
    /// Print the script each case runs as.
    dump: bool,
    /// Which executors to run.
    sides: Sides,
    /// Write the record of the cases that are not `SAME`.
    baseline: Option<PathBuf>,
}

impl Options {
    /// The corpus the crate ships, unless one is named.
    const DEFAULT_CORPUS: &'static str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/corpus");

    /// Reads the arguments, refusing an unknown one rather than guessing.
    fn parse() -> Result<Self, String> {
        let mut arguments = std::env::args().skip(1);
        let mut options = Self {
            corpus: PathBuf::from(Self::DEFAULT_CORPUS),
            only: Vec::new(),
            all: false,
            json: false,
            dump: false,
            sides: Sides::Both,
            baseline: None,
        };
        while let Some(argument) = arguments.next() {
            match argument.as_str() {
                "--corpus" => match arguments.next() {
                    Some(value) => options.corpus = PathBuf::from(value),
                    None => return Err(String::from("--corpus needs a directory")),
                },
                "--only" => match arguments.next() {
                    Some(value) => options.only.push(value),
                    None => return Err(String::from("--only needs a substring")),
                },
                "--baseline" => match arguments.next() {
                    Some(value) => options.baseline = Some(PathBuf::from(value)),
                    None => return Err(String::from("--baseline needs a path")),
                },
                "--all" => options.all = true,
                "--json" => options.json = true,
                "--dump" => options.dump = true,
                "--side" => match arguments.next() {
                    Some(value) => match value.as_str() {
                        "rust" => options.sides = Sides::Rust,
                        "engine" => options.sides = Sides::Compiled,
                        "both" => options.sides = Sides::Both,
                        other => {
                            return Err(format!(
                                "--side takes rust, engine or both, not {other:?}"
                            ));
                        }
                    },
                    None => return Err(String::from("--side needs rust, engine or both")),
                },
                "--help" | "-h" => {
                    println!(
                        "script_matrix [--corpus <dir>] [--only <substring>]... [--all] [--json] \
                         [--dump] [--side rust|engine|both] [--baseline <path>]"
                    );
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        Ok(options)
    }

    /// Whether a case is in the selection.
    fn selects(&self, case: &Case) -> bool {
        if self.only.is_empty() {
            return true;
        }
        self.only.iter().any(|needle| case.name.contains(needle))
    }
}
