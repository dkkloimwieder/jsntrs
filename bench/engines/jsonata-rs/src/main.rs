// Benchmark CLI for jsonata-rs (https://github.com/Stedi/jsonata-rs).
// Mirrors jsntrs-bench's interface so bench/run_matrix.sh can drive both:
//   jsonata-rs-bench -expr 'Account.Name' -datafile data.json -n 1000
//
// METHODOLOGY ASYMMETRIES (also documented in bench/README.md):
//   * jsonata-rs has no public pre-parsed-input path: evaluate() takes the
//     input document as &str and re-parses it on every call, so its timings
//     include per-iteration JSON parsing that the other engines pay once.
//     The harness registry labels this engine `parse_per_iter`.
//   * The Bump arena never frees during a run, so memory grows with -n and
//     payload size. Large payloads are expected to be probe-gated by the
//     orchestrator's --probe-budget rather than run at full iteration count.

#[path = "../../args.rs"]
mod args;

use args::Args;
use bumpalo::Bump;
use jsonata_rs::JsonAta;
use std::process::ExitCode;

fn main() -> ExitCode {
    args::run(benchmark)
}

fn benchmark(args: &Args) -> Result<(), String> {
    let arena = Bump::new();
    let jsonata =
        JsonAta::new(&args.expr, &arena).map_err(|error| format!("parse failed: {error}"))?;

    let mut out = String::new();
    for _ in 0..args.iterations {
        let result = jsonata
            .evaluate(Some(&args.data), None)
            .map_err(|error| format!("eval failed: {error}"))?;
        if !result.is_undefined() {
            out = result.serialize(false);
        }
    }

    if !out.is_empty() {
        println!("{out}");
    }
    Ok(())
}
