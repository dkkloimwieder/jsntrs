//! DHAT allocation profiler for jsntrs.
//!
//! Usage:
//!   cargo run --features dhat-heap --bin jsntrs-dhat -- &lt;mode&gt; \[options\]
//!
//! Modes:
//!   parse  -datafile FILE          Profile JSON parsing
//!   eval   -expr EXPR -datafile FILE [-n ITERS]  Profile evaluation
//!
//! Produces dhat-heap.json in the working directory.
//! View at <https://nnethercote.github.io/dh_view/dh_view.html>

// No `#[cfg(feature = "dhat-heap")]` guards below: the `[[bin]]` entry in
// Cargo.toml declares `required-features = ["dhat-heap"]`, so cargo skips
// this target entirely when the feature is off and the guards could never
// choose the other arm. The one that existed printed "rebuild with
// --features dhat-heap" from a binary that only exists with the feature on.
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

const USAGE: &str =
    "usage: jsntrs-dhat parse -datafile FILE | eval -datafile FILE -expr EXPR [-n ITERS]";

fn main() {
    if let Err(message) = run() {
        eprintln!("{message}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    use jsntrs::{Environment, Expression, Value};
    use std::rc::Rc;

    let mut args = std::env::args().skip(1);
    let mode = args.next().ok_or(USAGE)?;
    if !matches!(mode.as_str(), "parse" | "eval") {
        return Err(format!("unknown mode: {mode}\n{USAGE}"));
    }
    let mut path = None;
    let mut source = None;
    let mut iterations: u64 = 1;
    while let Some(flag) = args.next() {
        let value = args
            .next()
            .ok_or_else(|| format!("missing value for {flag}"))?;
        match flag.as_str() {
            "-datafile" => path = Some(value),
            "-expr" if mode == "eval" => source = Some(value),
            "-n" if mode == "eval" => {
                iterations = value
                    .parse()
                    .map_err(|e| format!("invalid -n {value:?}: {e}"))?;
            }
            _ => return Err(format!("unknown {mode} option: {flag}")),
        }
    }
    let path = path.ok_or("-datafile required")?;
    if mode == "eval" && source.is_none() {
        return Err("-expr required".into());
    }

    let _profiler = dhat::Profiler::new_heap();
    let data = std::fs::read_to_string(&path).map_err(|e| format!("read {path}: {e}"))?;
    if mode == "parse" {
        eprintln!("parsing {} bytes...", data.len());
    }
    let input = Value::from_json_str(&data).map_err(|e| format!("input JSON error: {e}"))?;
    let Some(source) = source else {
        eprintln!(
            "done. type: {}",
            if input.is_object() { "object" } else { "other" }
        );
        return Ok(());
    };

    let expr = Expression::compile(&source).map_err(|e| format!("compile: {e}"))?;
    let mut env = Environment::new();
    jsntrs::register_all(&mut env);
    let env = Rc::new(env);
    eprintln!(
        "evaluating '{source}' x {iterations} on {} bytes...",
        data.len()
    );
    let mut result = Value::Undefined;
    for _ in 0..iterations {
        result = expr
            .evaluate_with_env(&input, &env)
            .map_err(|e| format!("evaluation error: {e}"))?;
    }
    eprintln!(
        "result type: {}",
        if result.is_array() { "array" } else { "scalar" }
    );
    Ok(())
}
