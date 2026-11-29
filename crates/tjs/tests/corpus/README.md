# The script matrix corpus

One `.tjs` file per case. Each case is a small script that leaves its answer in
the global `out`; `crates/tjs/examples/script_matrix` runs the case through both
executors — the Rust executor and the compiled engine's own entry — and compares
the two answers. `crates/tjs/tests/script_matrix.rs` runs the whole corpus and
compares the set of disagreements with `tests/fixtures/script_matrix.txt`.

## Writing a case

* **`out` is the answer.** Assign it; do not `return`. A case that returns
  skips the reporter, and a case that raises leaves `out` alone on purpose.
* **Name what the case pins, then cite the engine.** The first comment line is
  the rule in one sentence, the second is
  `reference/krkr2/cpp/core/tjs2/<file>:<line>`. A case without both is not
  evidence.
* **Do not `_mx`.** The names beginning with `_mx` belong to the reporter.
  A case runs on an engine of its own, so nothing else can leak between cases.
* **Defeat the constant folder.** The generator folds an operation whose
  operands are both constants, and a folded operation never reaches the
  instruction the case is named for. `function w(x) { return x; }` at the top of
  a case is the bypass: write `w(1) + w(2)`, not `1 + 2`.
* **Ask for what you can compare.** An object's text carries the addresses it
  holds, which the matrix blanks out before comparing; where an object's class
  matters, ask for it explicitly (`typeof`, a member, `instanceof`, a rendered
  string). An octet has no text form at all.

## Running

```sh
cargo run -p tjs --example script_matrix                       # the report
cargo run -p tjs --example script_matrix -- --json             # the machine form
cargo run -p tjs --example script_matrix -- --only arrays/     # a selection
cargo run -p tjs --example script_matrix -- --dump --only <case>  # the script
cargo run -p tjs --example script_matrix -- --side rust --only <case>  # one side
```

`--dump` prints the exact script a case runs as, reporter included, so a
divergence can be reproduced by hand. `--side` runs one executor alone, which is
how a case that takes the process down is attributed to a side.

## Burning down the record

`tests/fixtures/script_matrix.txt` holds every case the two executors disagree
on, with both answers. A disagreement is recorded, never hidden: a case whose
answer on the two sides differs IS the finding. The record is regenerated only
after a review, with

```sh
cargo run -p tjs --example script_matrix -- --baseline crates/tjs/tests/fixtures/script_matrix.txt
```

and a fixed disagreement is deleted from it in the same change that fixes the
executor.

## What the corpus cannot reach

These are gaps outside the two executors, recorded here so that the next person
does not re-discover them:

* **`for`-`in` does not exist in the front end.** `for (k in a)` and
  `for (var k in a)` are syntax errors, so collection enumeration — and with it
  the enumeration order of a dictionary — cannot be reached from source at all.
  The compiled engine has the member enumerator (`tjsInterCodeExec.cpp:2760`);
  nothing here emits the instruction that reaches it.
* **`try` has no `finally`.** A `try` needs a `catch` clause and the grammar
  stops there, so no case can pin what a `finally` would do to a `return`.
* **A precompiled container cannot be run.** `tests/bytecode.rs` reads the
  `TJS2100` container, but nothing in this tree loads one into a script block
  (the loader was deleted), so there is no second executor path to compare.
* **Unbounded recursion takes the process down.** Neither executor counts call
  depth, so a getter that reads itself overflows the stack and aborts the
  runner; the case would take the harness with it and leave no report.
* **`octet + text` segfaults the compiled engine.** `var o = <%01%>; o + "a"`
  kills the compiled engine process, so the case cannot be run in one process;
  the Rust executor raises a conversion error there. `--side engine` and
  `--side rust` reproduce it.
* **The far-past `Date` epoch disagrees, and depends on the zone.** On a machine
  in Asia/Hong_Kong, `(new Date(0)).getTime()` answers `-62167248000000` on the
  Rust executor and `-62167246602000` on the compiled engine; the two sides
  also read different zone offsets for that instant. A recorded answer would be
  a property of the machine, so the corpus keeps only the zone-independent date
  cases.
