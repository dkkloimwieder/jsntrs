//! Command-line interface shared by the two Rust comparison benchmarks.

use std::process::ExitCode;

pub struct Args {
    pub expr: String,
    pub data: String,
    pub iterations: u64,
}

impl Args {
    fn read() -> Result<Self, String> {
        let mut input = std::env::args().skip(1);
        let mut args = Self {
            expr: String::new(),
            data: "{}".to_owned(),
            iterations: 1,
        };
        while let Some(flag) = input.next() {
            let mut value = || {
                input
                    .next()
                    .ok_or_else(|| format!("missing value for {flag}"))
            };
            match flag.as_str() {
                "-expr" => args.expr = value()?,
                "-data" => args.data = value()?,
                "-datafile" => {
                    let path = value()?;
                    args.data = std::fs::read_to_string(&path)
                        .map_err(|error| format!("cannot read {path}: {error}"))?;
                }
                "-n" => {
                    args.iterations = value()?
                        .parse()
                        .map_err(|error| format!("invalid -n: {error}"))?;
                }
                _ => {}
            }
        }
        if args.expr.is_empty() {
            return Err(format!(
                "usage: {} -expr EXPR [-data JSON | -datafile FILE] [-n ITERS]",
                env!("CARGO_PKG_NAME")
            ));
        }
        Ok(args)
    }
}

pub fn run(benchmark: fn(&Args) -> Result<(), String>) -> ExitCode {
    match Args::read().and_then(|args| benchmark(&args)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}
