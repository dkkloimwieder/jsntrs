# jsntrs

A [JSONata](https://jsonata.org) 2.x query and transformation engine for
Rust, ported from [gnata](https://github.com/recolabs/gnata), a Go
implementation of JSONata. The crate passes the project's conformance suite
on both regex backends and compiles to WebAssembly. You can use either
`«Hello {name}»` or `<<Hello {name}>>` to build a string from input data.
[JSONata template strings](https://docs.jsonata.org/other-operators)

## Quick start

```rust
use jsntrs::Expression;

fn main() -> Result<(), jsntrs::JsonataError> {
    let expr = Expression::compile("$sum(Order.Product.(Price * Quantity))")?;
    let result = expr.evaluate(r#"{
        "Order": [
            {"Product": [{"Price": 34.5, "Quantity": 2}]},
            {"Product": [{"Price": 21.5, "Quantity": 1}]}
        ]
    }"#)?;
    assert_eq!(result.as_f64(), Some(90.5));
    Ok(())
}
```

A compiled `Expression` is `Send + Sync` and cheap to `Clone` (the AST is
shared), so compile once and evaluate many times — including from multiple
threads. If you already have a parsed `Value`, use `evaluate_value` to
skip JSON parsing.

## Custom functions

```rust
use std::sync::Arc;
use jsntrs::{CustomFunc, Expression, JsonataError, Value, new_custom_env};

fn main() -> Result<(), JsonataError> {
    let double: CustomFunc = Arc::new(|args, _focus| {
        let n = args.first().and_then(Value::as_f64)
            .ok_or_else(|| JsonataError::new("T0410", "double expects a number"))?;
        Ok(Value::Number(n * 2.0))
    });
    let env = new_custom_env(&[("double".into(), double)]);
    let expr = Expression::compile("$double(21)")?;
    let result = expr.evaluate_with_env(&Value::Undefined, &env)?;
    assert_eq!(result.as_f64(), Some(42.0));
    Ok(())
}
```

See [`examples/`](examples/) for variables, error handling, streaming
evaluation, and more.

## Cargo features

| Feature | Default | Purpose |
|---|---|---|
| `regex` | yes | Full Unicode regex backend (RE2 semantics, no backtracking) |
| `regex-lite` | no | Smaller regex engine for WebAssembly builds. |
| `bench-bin` | no | Builds the `jsntrs-bench` command-line benchmark. |
| `mimalloc-alloc` | no | Selects mimalloc as the global allocator for the native `jsntrs-bench` binary. Enable it with `bench-bin`. |
| `dhat-heap` | no | Builds the native `jsntrs-dhat` heap profiler. |
| `internals` | no | Exposes unstable interfaces for repository tests and tools. |

At least one regex backend must be enabled; if both are, `regex` takes
precedence. To use `regex-lite`, disable default features and re-enable what
you need:

```toml
jsntrs = { version = "0.1", default-features = false, features = ["regex-lite"] }
```

## WebAssembly

The crate builds for `wasm32-unknown-unknown` and ships `wasm-bindgen`
bindings (compile, evaluate, format, highlight) in its `wasm` module.
The repository's `scripts/build-wasm.sh` builds with `regex-lite`, optimizes the module with `wasm-opt`, and reports its size.

## Performance

Compiled natively, this engine outperforms the Go implementation on all 32
benchmarks in the cross-language suite (median 1.7x, up to 2.5x), the
competing Rust implementation
[jsonata-core](https://crates.io/crates/jsonata-core) (v2.2.5) on 31 of 32
(median 2.2x), and the reference JavaScript implementation by roughly an
order of magnitude (median 9x). The WASM build (WASI) typically lands
within ~1.4x of native Go. Those numbers were measured before this crate
was extracted from the combined Go+Rust repository; the full data lives at
<https://github.com/dkkloimwieder/gnata/blob/main/bench/benchmark_results.csv>.
To reproduce against the current tree (optionally pulling in jsonata-js,
Go gnata, jsonata-core, and jsonata-rs), see `bench/README.md` in this
repository.

## Semantics guarantees

- `undefined` and `null` are distinct: `undefined = undefined` is `false`,
  `null = null` is `true`
- Object key insertion order is preserved through all operations
- JSON output uses JavaScript's `Number.toString()` digits for finite numbers. The JSONata `$string` cast rounds non-integers to 15 significant digits.
- Tail-recursive calls run in a loop. Other recursive calls count toward the evaluator's depth limit.
- Regex uses finite-automaton semantics (no catastrophic backtracking)

## Minimum supported Rust version

The crate requires Rust 1.100 or later. CI checks compatibility with 1.100.0
and runs tests and Clippy on current stable Rust.

## License

MIT. See [LICENSE](LICENSE).
