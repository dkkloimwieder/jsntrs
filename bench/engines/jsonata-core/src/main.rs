// Benchmark CLI for jsonata-core (https://github.com/txjmb/jsonata-core).
// Mirrors jsntrs-bench's interface so bench/run_matrix.sh can drive both:
//   jsonata-core-bench -expr 'Account.Name' -datafile data.json -n 1000
//
// Methodology matches jsonata-core's own criterion benchmarks
// (benches/evaluator_bench.rs): parse the expression once, then a fresh
// Evaluator::new() per evaluation.

#[path = "../../args.rs"]
mod args;

use args::Args;
use jsonata_core::evaluator::Evaluator;
use jsonata_core::parser;
use jsonata_core::value::JValue;
use std::process::ExitCode;

fn main() -> ExitCode {
    args::run(benchmark)
}

fn benchmark(args: &Args) -> Result<(), String> {
    let ast = parser::parse(&args.expr).map_err(|error| format!("parse failed: {error}"))?;
    let input = JValue::from_json_str(&args.data)
        .map_err(|error| format!("invalid JSON input: {error}"))?;

    let mut result = JValue::Undefined;
    for _ in 0..args.iterations {
        result = Evaluator::new()
            .evaluate(&ast, &input)
            .map_err(|error| format!("eval failed: {error}"))?;
    }

    if result.is_undefined() {
        return Ok(());
    }
    println!(
        "{}",
        result
            .to_json_string()
            .map_err(|error| format!("serialize failed: {error}"))?
    );
    Ok(())
}
