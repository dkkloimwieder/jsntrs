# jsntrs

A [JSONata](https://jsonata.org) 2.x query and transformation engine for
native Rust and WebAssembly. The conformance suite contains 3,163 cases.
`cargo test` fails if any case fails or is skipped.

The engine crate lives in [`crates/jsntrs`](crates/jsntrs/) — see its
[README](crates/jsntrs/README.md) for the library API, cargo features, and
semantics guarantees.

## Quick start

```rust
use jsntrs::{Expression, JsonataError};

fn main() -> Result<(), JsonataError> {
    let expr = Expression::compile("$sum(Order.Product.(Price * Quantity))")?;
    let data = r#"{"Order": [{"Product": [{"Price": 34.5, "Quantity": 2}]}]}"#;
    let result = expr.evaluate(data)?;
    println!("{}", result.stringify(false)?); // 69
    Ok(())
}
```

## Repository layout

| Path | What |
|---|---|
| `crates/jsntrs/` | The engine crate (library, wasm bindings, criterion benches, fuzz targets) |
| `testdata/` | Conformance cases from jsonata-js and this project. See `testdata/NOTICE` and `docs/spec.md` for provenance and behavior. |
| `docs/` | Behavioral spec and reference docs distilled from the Go reference implementation |
| `bench/` | Optional cross-engine benchmark harness (jsonata-js, Go gnata, jsonata-core, jsonata-rs) — see `bench/README.md` |
| `scripts/build-wasm.sh` | Optimized WASM build (wasm-pack + wasm-opt → `pkg/`); wasm-opt is required |
| `playground.html` | Browser playground running the WASM build |

## WASM + playground

```sh
./scripts/build-wasm.sh          # writes pkg/jsntrs_bg.wasm and pkg/jsntrs.js
python3 -m http.server 8000      # then open http://localhost:8000/playground.html
```

The script uses `wasm-opt` from Binaryen and prints the final module size.
If Binaryen is unavailable, `--allow-unoptimized` skips the final `wasm-opt` pass and exits with status 3.

## Development

The minimum supported Rust version is 1.100. Install Rust with
[rustup](https://rustup.rs/). This repository selects the
stable toolchain and includes Clippy and rustfmt. Run these commands from
the repository root.

```sh
rustup update stable
cargo test --locked --workspace
cargo build --locked --workspace --release
cargo clippy --locked --workspace --release --all-targets -- -D warnings
cargo clippy --locked --workspace --release --all-targets --all-features -- -D warnings
cargo clippy --locked --manifest-path crates/jsntrs/fuzz/Cargo.toml --bins -- -D warnings
cargo fmt --all --check
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --all-features --no-deps
```

To build the WebAssembly crate, install its target and build with `regex-lite`.

```sh
rustup target add wasm32-unknown-unknown
cargo clippy --locked -p jsntrs --release --target wasm32-unknown-unknown --no-default-features --features regex-lite --lib -- -D warnings
cargo build --locked -p jsntrs --release --target wasm32-unknown-unknown --no-default-features --features regex-lite
```

CI tests each regex backend and their combined feature configuration. CI builds
the native documentation with default features and with all features enabled.
It also checks links in private API documentation and builds the WebAssembly
documentation on current stable Rust.
Cargo, Clippy, and rustdoc warnings fail the workflow.

After `./scripts/build-wasm.sh`, run `node --test crates/jsntrs/tests/wasm-api.mjs`
to test the browser API.

## Provenance

jsntrs began as a Rust port of [gnata](https://github.com/recolabs/gnata),
an independent Go implementation of JSONata. The port was developed in the
combined repository [dkkloimwieder/gnata](https://github.com/dkkloimwieder/gnata),
which retains the full development history and the Go reference
implementation. See [NOTICE](NOTICE).

## License

MIT. See [LICENSE](LICENSE).
