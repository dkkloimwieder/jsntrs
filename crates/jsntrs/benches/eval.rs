//! Benchmark: JSONata evaluation at different payload sizes.
//!
//! Separates parse cost from eval cost. Data is pre-parsed from disk
//! fixtures; only expression evaluation is measured.

use std::rc::Rc;

use compact_str::CompactString;
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use jsntrs::Environment;
use jsntrs::Expression;
use jsntrs::{StreamEvaluator, Value};

/// Fixture directory, anchored at compile time so the benches work no matter
/// the current directory (workspace root, crate dir, or a direct binary run).
const BENCH_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../bench");

/// Short-key fixtures (original + mixed values). Same expressions apply.
const FIXTURES_SHORT: &[(&str, &str)] = &[
    ("tiny_4", "data.json"),
    ("1k", "data_1k.json"),
    ("10k", "data_10k.json"),
    ("10k_mixed", "data_10k_mixed.json"),
    ("100k", "data_100k.json"),
    ("100k_mixed", "data_100k_mixed.json"),
];

/// Long-key fixtures. Need different expressions matching long field names.
const FIXTURES_LONG: &[(&str, &str)] = &[
    ("10k_long", "data_10k_long.json"),
    ("100k_long", "data_100k_long.json"),
];

/// Read a fixture, or skip it with a notice: the large fixtures are
/// gitignored and regenerated with `python3 bench/generate_fixtures.py`.
fn load(file: &str) -> Option<String> {
    let path = format!("{BENCH_DIR}/{file}");
    match std::fs::read_to_string(&path) {
        Ok(s) => Some(s),
        Err(e) => {
            eprintln!("bench: skipping fixture {file}: {e}");
            None
        }
    }
}

/// Pre-parsed input ready for evaluation.
struct PreparedInput {
    value: Value,
    env: Rc<Environment>,
}

impl PreparedInput {
    fn from_file(file: &str) -> Option<Self> {
        let json_str = load(file)?;
        let value = Value::from_json_str(&json_str).unwrap();
        let mut env = Environment::new();
        jsntrs::register_all(&mut env);
        env.bind(CompactString::from("$"), value.clone());
        let env = Rc::new(env);
        Some(PreparedInput { value, env })
    }
}

fn bench_eval(c: &mut Criterion) {
    let short_expressions: &[(&str, &str)] = &[
        ("path_simple", "Account.Name"),
        ("path_nested", "Account.Order.Product.SKU"),
        ("filter", "Account.Order.Product[UnitPrice > 50].SKU"),
        (
            "aggregation",
            "$sum(Account.Order.Product.(UnitPrice * Quantity * (1 - Discount)))",
        ),
        ("comparison", "Account.Name = \"Firefly\""),
        ("func_count", "$count(Account.Order.Product.SKU)"),
    ];

    let long_expressions: &[(&str, &str)] = &[
        (
            "path_nested",
            "Account.Order.Product.StockKeepingUnitIdentifier",
        ),
        (
            "filter",
            "Account.Order.Product[UnitPriceWithTaxIncluded > 50].StockKeepingUnitIdentifier",
        ),
        (
            "aggregation",
            "$sum(Account.Order.Product.(UnitPriceWithTaxIncluded * QuantityInWarehouseStock * (1 - ApplicableDiscountPercentage)))",
        ),
        (
            "func_count",
            "$count(Account.Order.Product.StockKeepingUnitIdentifier)",
        ),
    ];

    // Short-key fixtures with short expressions
    for &(expr_name, expr_src) in short_expressions {
        let mut group = c.benchmark_group(format!("eval/{expr_name}"));
        let compiled = Expression::compile(expr_src).unwrap();

        for &(size_name, path) in FIXTURES_SHORT {
            let Some(input) = PreparedInput::from_file(path) else {
                continue;
            };
            group.bench_with_input(BenchmarkId::new("rust", size_name), &(), |b, ()| {
                b.iter(|| {
                    let result = compiled
                        .evaluate_with_env(&input.value, &input.env)
                        .unwrap();
                    criterion::black_box(result);
                });
            });
        }
        group.finish();
    }

    // Long-key fixtures with long expressions
    for &(expr_name, expr_src) in long_expressions {
        let mut group = c.benchmark_group(format!("eval_long/{expr_name}"));
        let compiled = Expression::compile(expr_src).unwrap();

        for &(size_name, path) in FIXTURES_LONG {
            let Some(input) = PreparedInput::from_file(path) else {
                continue;
            };
            group.bench_with_input(BenchmarkId::new("rust", size_name), &(), |b, ()| {
                b.iter(|| {
                    let result = compiled
                        .evaluate_with_env(&input.value, &input.env)
                        .unwrap();
                    criterion::black_box(result);
                });
            });
        }
        group.finish();
    }
}

/// Benchmark the full pipeline (parse + eval) to show end-to-end cost.
fn bench_end_to_end(c: &mut Criterion) {
    let mut group = c.benchmark_group("end_to_end");

    // Short-key fixtures
    let compiled_short = Expression::compile("Account.Order.Product.SKU").unwrap();
    for &(size_name, path) in FIXTURES_SHORT {
        let Some(json_str) = load(path) else {
            continue;
        };

        group.bench_with_input(
            BenchmarkId::new("parse_and_eval", size_name),
            &json_str,
            |b, data| {
                b.iter(|| {
                    let value = Value::from_json_str(data).unwrap();
                    let mut env = Environment::new();
                    jsntrs::register_all(&mut env);
                    env.bind(CompactString::from("$"), value.clone());
                    let env = Rc::new(env);
                    let result = compiled_short.evaluate_with_env(&value, &env).unwrap();
                    criterion::black_box(result);
                });
            },
        );
    }

    // Long-key fixtures
    let compiled_long =
        Expression::compile("Account.Order.Product.StockKeepingUnitIdentifier").unwrap();
    for &(size_name, path) in FIXTURES_LONG {
        let Some(json_str) = load(path) else {
            continue;
        };

        group.bench_with_input(
            BenchmarkId::new("parse_and_eval", size_name),
            &json_str,
            |b, data| {
                b.iter(|| {
                    let value = Value::from_json_str(data).unwrap();
                    let mut env = Environment::new();
                    jsntrs::register_all(&mut env);
                    env.bind(CompactString::from("$"), value.clone());
                    let env = Rc::new(env);
                    let result = compiled_long.evaluate_with_env(&value, &env).unwrap();
                    criterion::black_box(result);
                });
            },
        );
    }

    group.finish();
}

/// Measure first-seen key collection separately from JSON parsing.
fn bench_keys(c: &mut Criterion) {
    let expr = Expression::compile("$keys($)").unwrap();
    let mut group = c.benchmark_group("keys");
    for (name, objects, distinct) in [
        ("small", 8, 8),
        ("unique_512", 512, 512),
        ("unique_4096", 4096, 4096),
        ("repeated_4096", 4096, 8),
    ] {
        let rows: Vec<_> = (0..objects)
            .map(|i| {
                let mut row = jsntrs::ObjectMap::default();
                row.insert(format!("key{}", i % distinct).into(), Value::Null);
                Value::Object(Rc::new(row))
            })
            .collect();
        let input = Value::Array(rows.into());
        group.bench_function(name, |b| b.iter(|| expr.evaluate_value(&input).unwrap()));
    }
    group.finish();
}

/// Compare equivalent evaluation routes on the same tracked input.
fn bench_evaluation_plans(c: &mut Criterion) {
    let Some(doc) = load("data_1k.json") else {
        return;
    };
    let bytes = doc.as_bytes();
    let input = Value::from_json_bytes(bytes).unwrap();
    let mut group = c.benchmark_group("evaluation_plans");

    let comparison = Expression::compile("Account.Name = 'Firefly'").unwrap();
    let compare_tree = || {
        comparison
            .evaluate_value(&Value::from_json_bytes(bytes).unwrap())
            .unwrap()
    };
    let compare_tape = || comparison.evaluate_bytes(bytes).unwrap();
    assert_eq!(compare_tape(), compare_tree());
    group.bench_function("comparison/value", |b| b.iter(compare_tree));
    group.bench_function("comparison/tape", |b| b.iter(compare_tape));

    let mut stream = StreamEvaluator::new(Vec::new());
    let slots = [
        "Account.Name",
        "Account.Order.OrderID",
        "Account.Order.Product.SKU",
        "Account.Order.Product.Quantity",
    ]
    .map(|source| stream.compile(source).unwrap());
    let batch_tree = || {
        stream
            .eval_many(&Value::from_json_bytes(bytes).unwrap(), &slots)
            .unwrap()
    };
    let batch_tape = || stream.eval_many_bytes(bytes, &slots).unwrap();
    assert_eq!(batch_tape(), batch_tree());
    group.bench_function("batch/value", |b| b.iter(batch_tree));
    group.bench_function("batch/tape", |b| b.iter(batch_tape));

    let skus = (0..32)
        .map(|i| format!("'SKU-0000-{i:04}'"))
        .collect::<Vec<_>>()
        .join(",");
    let membership =
        Expression::compile(&format!("Account.Order.Product[SKU in [{skus}]].SKU")).unwrap();
    let lookup = || membership.evaluate_value(&input).unwrap();
    let prepared = lookup();
    jsntrs::fast_path_testing::set_fast_paths_disabled(true);
    let general = lookup();
    jsntrs::fast_path_testing::set_fast_paths_disabled(false);
    assert!(prepared.is_array());
    assert_eq!(prepared, general);
    for (name, disabled) in [("membership/general", true), ("membership/prepared", false)] {
        group.bench_function(name, |b| {
            jsntrs::fast_path_testing::set_fast_paths_disabled(disabled);
            b.iter(lookup);
            jsntrs::fast_path_testing::set_fast_paths_disabled(false);
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_eval,
    bench_end_to_end,
    bench_keys,
    bench_evaluation_plans
);
criterion_main!(benches);
