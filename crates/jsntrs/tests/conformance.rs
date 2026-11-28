//! Conformance test harness: runs the JSONata test suite from testdata/groups/.
//!
//! Each test case is a JSON file (or an array of them) with:
//! - `expr` / `expr-file`: JSONata expression, inline or in a sibling file
//! - `dataset` or `data`: input data (dataset name or inline JSON, where
//!   `dataset: null` leaves the dataset unset)
//! - `result`: expected result (if successful)
//! - `undefinedResult`: true if result should be undefined
//! - `code`, or `error: { code, token }`: expected error
//! - `token`: the token the reference attached to the error (counted and
//!   reported, deliberately not enforced — see [`TOKEN_FIELD_NOTE`])
//! - `bindings`: optional variable bindings
//! - `unordered`: compare arrays as multisets at every depth
//! - `timelimit`: milliseconds the evaluation may take (enforced, see
//!   [`TIMELIMIT_SLACK`])
//! - `depth`: the reference harness's timebox depth (counted and reported,
//!   see [`DEPTH_FIELD_NOTE`])
//!
//! Each case declares one expression and one expected outcome. Fields
//! outside the fixture schema can carry metadata.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use jsntrs::Environment;
use jsntrs::JsonataError;
use jsntrs::JsonataResult;
use jsntrs::Value;
use jsntrs::eval;
use jsntrs::{Parser, process_ast};
use serde::{Deserialize, Deserializer};
use serde_json::Value as JsonValue;
use serde_json::value::RawValue;

/// Multiplier applied to a fixture's `timelimit` before enforcing it.
///
/// The fixture limits come from the reference harness running an optimized
/// JIT; the conformance suite runs an unoptimized debug build, often under
/// parallel load. The limits exist to catch runaway evaluation, not to
/// benchmark, so enforce them with generous slack — a hang still fails, a
/// slow machine still passes.
const TIMELIMIT_SLACK: u32 = 20;

/// How often the watchdog wakes to check whether its evaluation finished.
const WATCHDOG_TICK: Duration = Duration::from_millis(5);

/// Why fixture `depth` values are counted but not enforced.
///
/// The reference harness's `timeboxExpression(expr, timelimit, depth)`
/// installs `__evaluate_entry`/`__evaluate_exit` hooks and throws `U1001`
/// once *`evaluate()` nesting* passes `depth`; jsonata-js itself has no
/// recursion cap (unboxed, `$factorial(100)` just returns 9.33e157). jsntrs
/// caps lambda-call depth natively at `DEFAULT_MAX_CALL_DEPTH` (100 frames),
/// and that native cap is what makes the fixtures' `U1001` expectations come
/// out right.
///
/// The two units are not interchangeable, and the fixtures prove it:
/// `tail-recursion/case001` (factorial(99) → result) and `case002`
/// (factorial(100) → U1001) both carry `"depth": 302`, so feeding 302 to a
/// call-depth cap would let case002 succeed and contradict its own pinned
/// error. Nor is there a knob to feed: `CallCounter::max` is fixed at
/// construction and no public setter exposes it. Counting and reporting is
/// therefore the honest treatment — the field is visible in every run's
/// summary instead of being dropped in silence.
const DEPTH_FIELD_NOTE: &str = "not enforced: the reference's `depth` counts evaluate() nesting; \
     jsntrs caps lambda-call depth natively (DEFAULT_MAX_CALL_DEPTH), which is what these \
     fixtures' U1001 expectations already pin";

/// Handle whose drop tells the watchdog thread its evaluation is over.
struct Watchdog {
    done: Arc<AtomicBool>,
    limit_ms: u64,
    started: Instant,
    budget: Duration,
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
    }
}

/// Start a watchdog for `limit_ms` (times [`TIMELIMIT_SLACK`]).
///
/// Returns the cancellation flag to hand the evaluator and a handle that
/// stops the thread when dropped. The evaluator polls the flag at call
/// boundaries and inside its hot loops, so a runaway expression unwinds
/// with `D3001` instead of hanging the suite.
fn start_watchdog(limit_ms: u64) -> (Arc<AtomicBool>, Watchdog) {
    let cancel = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let (thread_cancel, thread_done) = (Arc::clone(&cancel), Arc::clone(&done));
    let budget = Duration::from_millis(limit_ms).saturating_mul(TIMELIMIT_SLACK);
    let started = Instant::now();
    std::thread::spawn(move || {
        while !thread_done.load(Ordering::Relaxed) {
            let remaining = budget.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                thread_cancel.store(true, Ordering::Relaxed);
                return;
            }
            std::thread::sleep(remaining.min(WATCHDOG_TICK));
        }
    });
    (
        cancel,
        Watchdog {
            done,
            limit_ms,
            started,
            budget,
        },
    )
}

fn testdata_dir() -> PathBuf {
    // crates/jsntrs/tests/conformance.rs → testdata/ is at repo root
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest.join("../../testdata")
}

fn load_dataset(name: &str) -> Result<Value, String> {
    let path = testdata_dir().join("datasets").join(format!("{name}.json"));
    let data = std::fs::read_to_string(&path)
        .map_err(|error| format!("cannot read dataset {}: {error}", path.display()))?;
    Value::from_json_str(&data)
        .map_err(|error| format!("invalid dataset {}: {error}", path.display()))
}

#[derive(Debug)]
struct TestCase {
    expr: String,
    input: Value,
    expected: Expected,
    bindings: Vec<(String, Value)>,
    /// Fixture flag: compare arrays as multisets (any order, any depth),
    /// like the reference harness's deep-equal-in-any-order.
    unordered: bool,
    /// Fixture field `timelimit`: milliseconds the evaluation may take.
    /// Enforced with a watchdog that trips the cancellation flag, so a
    /// runaway expression fails the case instead of hanging the suite.
    timelimit: Option<u64>,
    /// Fixture field `depth`: the reference harness's timebox depth. Counted
    /// and reported, deliberately not enforced — see [`DEPTH_FIELD_NOTE`].
    depth: Option<u64>,
}

#[derive(Debug)]
enum Expected {
    Result(Value),
    Undefined,
    /// Expected error code and an optional token for the run summary.
    Error {
        code: String,
        token: Option<String>,
    },
}

#[derive(Deserialize)]
struct Fixture<'a> {
    #[serde(borrow, default, deserialize_with = "present")]
    expr: Option<&'a RawValue>,
    #[serde(rename = "expr-file", default, deserialize_with = "present")]
    expr_file: Option<String>,
    dataset: Option<String>,
    #[serde(default, deserialize_with = "present")]
    data: Option<JsonValue>,
    #[serde(default, deserialize_with = "present")]
    result: Option<JsonValue>,
    #[serde(rename = "undefinedResult", default)]
    undefined_result: bool,
    #[serde(default, deserialize_with = "present")]
    code: Option<String>,
    #[serde(borrow, default, deserialize_with = "present")]
    error: Option<&'a RawValue>,
    #[serde(default, deserialize_with = "present")]
    token: Option<String>,
    #[serde(default)]
    bindings: serde_json::Map<String, JsonValue>,
    #[serde(default)]
    unordered: bool,
    #[serde(default, deserialize_with = "present")]
    timelimit: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    depth: Option<u64>,
}

#[derive(Deserialize)]
struct FixtureError {
    code: String,
    #[serde(default, deserialize_with = "present")]
    token: Option<String>,
}

/// Use `None` only when a field is absent, and let its value type handle null.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

fn load_test_cases(path: &Path) -> Result<Vec<TestCase>, String> {
    let content = std::fs::read_to_string(path).map_err(|error| format!("cannot read: {error}"))?;
    parse_test_cases(&content, path.parent().unwrap_or(Path::new(".")))
}

fn parse_test_cases(content: &str, dir: &Path) -> Result<Vec<TestCase>, String> {
    if !content.trim_start().starts_with('[') {
        return parse_test_object(content, dir).map(|case| vec![case]);
    }

    let cases: Vec<&RawValue> =
        serde_json::from_str(content).map_err(|error| format!("invalid fixture array: {error}"))?;
    if cases.is_empty() {
        return Err("fixture array must contain at least one case".to_string());
    }

    cases
        .into_iter()
        .enumerate()
        .map(|(index, case)| {
            parse_test_object(case.get(), dir)
                .map_err(|error| format!("case {}: {error}", index + 1))
        })
        .collect()
}

/// Double the backslash of every lone surrogate escape in an expression.
///
/// `\uD800` with no low-surrogate partner denotes a code point UTF-8 cannot
/// encode, so `serde_json` refuses to decode the expression. Doubling the backslash
/// turns the escape into the six literal characters `\uD800`, which is
/// exactly what the JSONata lexer needs to see: it is the lexer that rejects
/// a lone surrogate escape (D3140), where the reference — whose strings are
/// UTF-16 — carries the lone surrogate to the builtin and fails there.
///
/// Well-formed surrogate *pairs* are left untouched so they keep decoding to
/// the astral character they denote. Backslash runs are tracked, so a
/// literal `\\uD800` (backslash, then the text `uD800`) is not mistaken for
/// an escape.
fn escape_lone_surrogates(content: &str) -> String {
    fn hex4(bytes: &[u8], at: usize) -> Option<u32> {
        let hex = bytes.get(at..at + 4)?;
        u32::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()
    }

    let bytes = content.as_bytes();
    let mut out = String::with_capacity(content.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            // Copy one whole UTF-8 character.
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i] & 0xC0) == 0x80 {
                i += 1;
            }
            out.push_str(&content[start..i]);
            continue;
        }
        // An escape. `\uXXXX` needs inspecting; anything else (including
        // `\\`) is copied whole so its second character can't start one.
        match (bytes.get(i + 1), hex4(bytes, i + 2)) {
            (Some(b'u'), Some(0xD800..=0xDBFF)) => {
                let paired = bytes.get(i + 6) == Some(&b'\\')
                    && bytes.get(i + 7) == Some(&b'u')
                    && matches!(hex4(bytes, i + 8), Some(0xDC00..=0xDFFF));
                if paired {
                    out.push_str(&content[i..i + 12]);
                    i += 12;
                } else {
                    out.push('\\');
                    out.push_str(&content[i..i + 6]);
                    i += 6;
                }
            }
            (Some(b'u'), Some(0xDC00..=0xDFFF)) => {
                // A low surrogate reached here without a high one before it.
                out.push('\\');
                out.push_str(&content[i..i + 6]);
                i += 6;
            }
            (Some(_), _) => {
                out.push('\\');
                i += 1;
                let start = i;
                i += 1;
                while i < bytes.len() && (bytes[i] & 0xC0) == 0x80 {
                    i += 1;
                }
                out.push_str(&content[start..i]);
            }
            (None, _) => {
                out.push('\\');
                i += 1;
            }
        }
    }
    out
}

fn parse_test_object(content: &str, dir: &Path) -> Result<TestCase, String> {
    if !content.trim_start().starts_with('{') {
        return Err("fixture case must be a JSON object".to_string());
    }
    let fixture: Fixture<'_> =
        serde_json::from_str(content).map_err(|error| format!("invalid fixture case: {error}"))?;
    let expr = match (fixture.expr, fixture.expr_file) {
        (Some(expr), None) => serde_json::from_str(expr.get())
            .or_else(|_| serde_json::from_str(&escape_lone_surrogates(expr.get())))
            .map_err(|error| format!("invalid expr: {error}"))?,
        (None, Some(file)) => {
            let path = dir.join(file);
            std::fs::read_to_string(&path)
                .map_err(|error| format!("cannot read expr-file {}: {error}", path.display()))?
        }
        _ => return Err("declare exactly one of expr and expr-file".to_string()),
    };

    let input = match (fixture.dataset, fixture.data) {
        (Some(dataset), None) => load_dataset(&dataset)?,
        (None, Some(data)) => Value::from_json(data),
        (None, None) => Value::Undefined,
        (Some(_), Some(_)) => return Err("declare at most one of dataset and data".to_string()),
    };

    let error = match (fixture.code, fixture.error, fixture.token) {
        (None, None, None) => None,
        (Some(code), None, token) => Some(FixtureError { code, token }),
        (None, Some(value), None) if value.get().starts_with('{') => Some(
            serde_json::from_str(value.get()).map_err(|error| format!("invalid error: {error}"))?,
        ),
        (None, Some(_), None) => return Err("error must be a JSON object".to_string()),
        (None, _, Some(_)) => return Err("top-level token requires a top-level code".to_string()),
        (Some(_), Some(_), _) => return Err("declare at most one of code and error".to_string()),
    };
    let expected = match (error, fixture.result, fixture.undefined_result) {
        (Some(FixtureError { code, token }), None, false) => {
            if code.is_empty() {
                return Err("error code must not be empty".to_string());
            }
            Expected::Error { code, token }
        }
        (None, Some(result), false) => Expected::Result(Value::from_json(result)),
        (None, None, true) => Expected::Undefined,
        _ => {
            return Err(
                "declare exactly one expectation: code, error, result, or undefinedResult: true"
                    .to_string(),
            );
        }
    };

    Ok(TestCase {
        expr,
        input,
        expected,
        bindings: fixture
            .bindings
            .into_iter()
            .map(|(name, value)| (name, Value::from_json(value)))
            .collect(),
        unordered: fixture.unordered,
        timelimit: fixture.timelimit,
        depth: fixture.depth,
    })
}

/// What running one case produced.
#[derive(Debug)]
enum Outcome {
    /// Expectation met.
    Pass,
    /// Error code met; the fixture also states an error `token` the engine
    /// did not attach. Counted and reported, deliberately not enforced —
    /// see [`TOKEN_FIELD_NOTE`].
    TokenMismatch {
        /// Human-readable detail for the run summary.
        detail: String,
    },
    /// Expectation not met.
    Fail(String),
}

/// Check an error against the fixture's expectation.
///
/// Match the error code and record token differences for the summary.
fn check_error(expected: &Expected, err: &JsonataError, stage: &str) -> Outcome {
    match expected {
        Expected::Error { code, token } => {
            if err.code != *code {
                return Outcome::Fail(format!(
                    "expected error {code}, got {stage} error {}: {}",
                    err.code, err.message
                ));
            }
            match token {
                Some(want) if err.token != *want => Outcome::TokenMismatch {
                    detail: format!(
                        "error {code}: fixture states token {want:?}, engine attached {:?} ({})",
                        err.token, err.message
                    ),
                },
                _ => Outcome::Pass,
            }
        }
        Expected::Undefined => {
            Outcome::Fail(format!("expected undefined, got {stage} error: {err}"))
        }
        Expected::Result(v) => Outcome::Fail(format!(
            "expected result {}, got {stage} error: {err}",
            describe(v)
        )),
    }
}

fn timelimit_failure(watchdog: &Watchdog, result: &JsonataResult) -> Option<Outcome> {
    if watchdog.started.elapsed() < watchdog.budget {
        return None;
    }
    let limit = watchdog.limit_ms;
    let evaluation = match result {
        Ok(_) => "evaluation returned a value".to_string(),
        Err(error) => format!("evaluation returned {error}"),
    };
    Some(Outcome::Fail(format!(
        "exceeded timelimit of {limit}ms (enforced at {TIMELIMIT_SLACK}x for debug builds), {evaluation}"
    )))
}

fn run_test_case(tc: &TestCase) -> Outcome {
    // Parse.
    let parse_result = Parser::parse(&tc.expr);
    let (mut arena, root) = match parse_result {
        Ok(r) => r,
        Err(e) => return check_error(&tc.expected, &e, "parse"),
    };

    // Process AST.
    let root = match process_ast(&mut arena, root) {
        Ok(r) => r,
        Err(e) => return check_error(&tc.expected, &e, "process"),
    };

    // Set up environment with stdlib.
    let mut env = Environment::new();
    jsntrs::register_all(&mut env);
    // Start the fixture budget after compilation and stdlib setup. It covers
    // the evaluation and its input and variable bindings.
    let watchdog = tc.timelimit.map(start_watchdog);
    if let Some((cancel, _)) = &watchdog {
        env.set_cancel_token(Arc::clone(cancel));
    }
    // Bind $$ (root input reference) — Go does env.Bind("$", data).
    if !tc.input.is_undefined() {
        env.bind("$", tc.input.clone());
    }
    for (name, value) in &tc.bindings {
        env.bind(name.clone(), value.clone());
    }
    let env = Rc::new(env);

    // Evaluate.
    let result = eval(&Arc::new(arena), root, &tc.input, &env);

    // Check elapsed time even if the watchdog thread has yet to run.
    if let Some((_, watchdog)) = &watchdog
        && let Some(failure) = timelimit_failure(watchdog, &result)
    {
        return failure;
    }

    match (&tc.expected, result) {
        (Expected::Error { .. }, Err(e)) => check_error(&tc.expected, &e, "eval"),
        (Expected::Error { code, .. }, Ok(val)) => Outcome::Fail(format!(
            "expected error {code}, got value: {}",
            describe(&val)
        )),
        (Expected::Undefined, Ok(val)) => {
            if val.is_undefined() {
                Outcome::Pass
            } else {
                Outcome::Fail(format!("expected undefined, got: {}", describe(&val)))
            }
        }
        (Expected::Result(expected), Ok(actual)) => {
            if values_match(expected, &actual, tc.unordered) {
                Outcome::Pass
            } else {
                Outcome::Fail(format!(
                    "result mismatch:\n  expected: {}\n  actual:   {}",
                    describe(expected),
                    describe(&actual)
                ))
            }
        }
        (Expected::Undefined, Err(e)) => {
            Outcome::Fail(format!("expected undefined, got error: {e}"))
        }
        (Expected::Result(expected), Err(e)) => Outcome::Fail(format!(
            "expected result {}, got error: {e}",
            describe(expected)
        )),
    }
}

/// Compare expected against actual as `Value`s, not as JSON.
///
/// `to_json()` maps `Undefined`, `Null` and every non-finite number to JSON
/// `null`, so a JSON-level comparison cannot tell "no value" from "the null
/// value" — an `undefined` where the fixture pins `null` used to pass
/// silently. Structural `Value` comparison keeps them apart at every depth:
///
/// - `Undefined` and `Null` are distinct, as are non-finite numbers.
/// - Numbers compare exactly (`==`, plus NaN == NaN). Exact ECMAScript
///   number output is a crate invariant, so a fixture that only matches
///   within a tolerance is a fixture that pins the wrong number. The 1e-10
///   absolute tolerance this replaced turned out to be load-bearing for
///   nothing: every case passes without it.
/// - Internal variants (`Sequence`, functions) never equal a fixture value:
///   a fixture is decoded from JSON and cannot contain one, and a `Sequence`
///   reaching the harness would be an invariant violation, not a match.
/// - With `unordered`, arrays compare as multisets at every depth (the
///   reference harness's deep-equal-in-any-order for `"unordered": true`).
/// - Ordered cases also compare object key order (INV-KEY-ORDER).
fn values_match(expected: &Value, actual: &Value, unordered: bool) -> bool {
    match (expected, actual) {
        (Value::Undefined, Value::Undefined) | (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        #[expect(clippy::float_cmp, reason = "Fixtures require exact numeric equality")]
        (Value::Number(x), Value::Number(y)) => x == y || (x.is_nan() && y.is_nan()),
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            if x.len() != y.len() {
                return false;
            }
            if unordered {
                let mut unmatched: Vec<&Value> = y.iter().collect();
                for item in x.iter() {
                    match unmatched.iter().position(|c| values_match(item, c, true)) {
                        Some(i) => {
                            unmatched.swap_remove(i);
                        }
                        None => return false,
                    }
                }
                true
            } else {
                x.iter()
                    .zip(y.iter())
                    .all(|(p, q)| values_match(p, q, false))
            }
        }
        (Value::Object(x), Value::Object(y)) if !unordered => {
            x.len() == y.len()
                && x.iter()
                    .zip(y.iter())
                    .all(|((k, v), (other_key, other_value))| {
                        k == other_key && values_match(v, other_value, false)
                    })
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|bv| values_match(v, bv, unordered)))
        }
        // Includes internal variants, even when the two values have the same type.
        _ => false,
    }
}

/// Render a `Value` for failure messages, spelling out `undefined`
/// (which JSON cannot express) wherever it appears.
fn describe(v: &Value) -> String {
    match v {
        Value::Undefined => "undefined".to_string(),
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(describe).collect();
            format!("[{}]", inner.join(","))
        }
        Value::Object(obj) => {
            let inner: Vec<String> = obj
                .iter()
                .map(|(k, val)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k.as_str()).unwrap_or_default(),
                        describe(val)
                    )
                })
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        Value::Number(n) if !n.is_finite() => format!("{n}"),
        v if v.is_sequence() => "<internal Sequence — invariant violation>".to_string(),
        v if v.is_function() => "<function>".to_string(),
        other => serde_json::to_string(&other.to_json()).unwrap_or_default(),
    }
}

/// Why fixture `token` values are counted but not enforced.
///
/// The JSONata documentation shows two token values, both in illustrative
/// error objects. See `docs/behaviors.md` §2.0 for error-code provenance.
///
/// The fixtures come from a suite generated by jsonata-js, so their tokens
/// are that parser's internals. Some are not source tokens at all: S0217's
/// token is the enclosing *node type* — `"path"`, `"binary"`, `"condition"`,
/// `"unary"`, `"function"` — which is an AST label the JSONata language has
/// no notion of. Pinning those would make another engine's parser structure
/// into this one's contract, which is exactly the inversion CLAUDE.md's
/// "the target is the specification" section exists to prevent.
///
/// So the engine still attaches tokens — they are useful to callers, and
/// jsntrs-hyj made them accurate — but a difference is reported rather than
/// failed. The count below keeps the field visible: a token expectation that
/// stops being met shows up in the summary instead of vanishing.
const TOKEN_FIELD_NOTE: &str =
    "informational, fixture tokens reflect the reference parser (S0217's is an AST node type)";

/// Exact number of cases the suite must load and run.
///
/// A floor is not enough: a loader that silently drops half the fixtures
/// still clears one (the floor this replaces sat 33 cases below the real
/// total, so a third of a group could vanish unnoticed). Pin the count
/// instead. This is the single constant to bump when cases are added or
/// removed — the diff then always says how many, in one line.
const EXPECTED_CASE_TOTAL: u32 = 3163;

/// Return each fixture and its group-relative label in a stable order.
fn fixture_files() -> Vec<(String, PathBuf)> {
    let groups = testdata_dir().join("groups");
    let mut files = Vec::new();
    for group in std::fs::read_dir(&groups).expect("cannot read testdata/groups") {
        let group = group.expect("cannot read group entry");
        if !group
            .file_type()
            .expect("cannot read group file type")
            .is_dir()
        {
            continue;
        }
        for entry in std::fs::read_dir(group.path()).expect("cannot read fixture directory") {
            let entry = entry.expect("cannot read fixture entry");
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "json") {
                let name = format!(
                    "{}/{}",
                    group.file_name().to_string_lossy(),
                    entry.file_name().to_string_lossy()
                );
                files.push((name, path));
            }
        }
    }
    files.sort_unstable_by(|a, b| a.1.cmp(&b.1));
    files
}

#[test]
fn conformance_suite() {
    let mut total = 0_u32;
    let mut passed = 0;
    let mut skipped = 0;
    let mut timelimited = 0;
    let mut depth_fixtures = 0;
    let mut token_expectations = 0;
    let mut token_mismatches: Vec<String> = Vec::new();
    let mut failures: Vec<(String, String)> = Vec::new();

    for (case_name, path) in fixture_files() {
        let test_cases = match load_test_cases(&path) {
            Ok(cases) => cases,
            Err(error) => {
                skipped += 1;
                eprintln!("SKIP {case_name}: {error}");
                continue;
            }
        };
        for (index, tc) in test_cases.iter().enumerate() {
            total += 1;
            timelimited += usize::from(tc.timelimit.is_some());
            depth_fixtures += usize::from(tc.depth.is_some());
            token_expectations += usize::from(matches!(
                tc.expected,
                Expected::Error { token: Some(_), .. }
            ));
            let label = || {
                if test_cases.len() == 1 {
                    case_name.clone()
                } else {
                    format!("{case_name}[{}]", index + 1)
                }
            };
            match run_test_case(tc) {
                Outcome::Pass => passed += 1,
                Outcome::TokenMismatch { detail } => {
                    passed += 1;
                    token_mismatches.push(format!("{}: {detail}", label()));
                }
                Outcome::Fail(msg) => failures.push((label(), msg)),
            }
        }
    }

    let failed = failures.len();
    eprintln!("\n═══ Conformance Suite Results ═══");
    eprintln!("Total:   {total}");
    eprintln!("Passed:  {passed}");
    eprintln!("Failed:  {failed}");
    eprintln!("Skipped: {skipped}");
    eprintln!(
        "Pass rate: {:.1}%",
        if total > 0 {
            f64::from(passed) / f64::from(total) * 100.0
        } else {
            0.0
        }
    );
    eprintln!("Timelimit fixtures: {timelimited} (enforced at {TIMELIMIT_SLACK}x by watchdog)");
    eprintln!("Depth fixtures:     {depth_fixtures} ({DEPTH_FIELD_NOTE})");
    eprintln!(
        "Token fixtures:     {token_expectations} state a token, {} differences among matching codes ({TOKEN_FIELD_NOTE})",
        token_mismatches.len(),
    );

    if !failures.is_empty() {
        eprintln!("\n── All failures ──");
        for (name, msg) in &failures {
            eprintln!("FAIL {name}: {msg}");
        }
    }

    if !token_mismatches.is_empty() {
        eprintln!("\n── Token differences (informational, not failures) ──");
        for detail in &token_mismatches {
            eprintln!("TOKEN {detail}");
        }
    }

    assert_eq!(failed, 0, "{failed} conformance tests failed");
    assert_eq!(
        skipped, 0,
        "{skipped} fixture files could not be loaded — see the SKIP lines above"
    );
    // Load sanity: the exact count, not a floor. Bump EXPECTED_CASE_TOTAL in
    // the same commit that adds or removes cases.
    assert_eq!(
        total, EXPECTED_CASE_TOTAL,
        "conformance case count changed: expected {EXPECTED_CASE_TOTAL}, ran {total} — \
         update EXPECTED_CASE_TOTAL if this is intended"
    );
}

// ── Harness self-tests ──────────────────────────────────────────────────
//
// The bug class this file was tightened against is a check that quietly
// stops checking: a fixture field parsed and dropped, a comparison that
// cannot see the difference it is asked about. Each tightening therefore
// gets a test that fails if it degrades back into a no-op.

#[test]
fn malformed_fixture_cases_are_rejected() {
    let cases = [
        ("[]", "at least one case"),
        (
            r#"[{"expr":"1","result":1}, null]"#,
            "case 2: fixture case must be a JSON object",
        ),
        (
            r#"[{"expr":"1","result":1}, {"result":2}]"#,
            "case 2: declare exactly one of expr and expr-file",
        ),
        (r#"{"expr":"missing"}"#, "declare exactly one expectation"),
        (
            r#"{"expr":"missing","undefinedResult":false}"#,
            "declare exactly one expectation",
        ),
        (
            r#"{"expr":"missing","undefinedResult":true,"result":null}"#,
            "declare exactly one expectation",
        ),
        (
            r#"{"expr":"1","expr-file":"another.jsonata","result":1}"#,
            "declare exactly one of expr and expr-file",
        ),
        (
            r#"{"expr":"1","expr":"2","result":1}"#,
            "duplicate field `expr`",
        ),
        (
            r#"{"expr":"1","dataset":"dataset5","data":null,"result":1}"#,
            "declare at most one of dataset and data",
        ),
        (r#"{"expr":"1","dataset":false,"result":1}"#, "invalid type"),
        (r#"{"expr":"1","timelimit":"1","result":1}"#, "invalid type"),
        (r#"{"expr":"1","depth":-1,"result":1}"#, "invalid value"),
        (
            r#"{"expr":"1","unordered":null,"result":1}"#,
            "invalid type",
        ),
        (r#"{"expr":"1","bindings":[],"result":1}"#, "invalid type"),
        (r#"{"expr":"1","token":"x","result":1}"#, "token requires"),
        (r#"{"expr":"1","code":null,"result":1}"#, "invalid type"),
        (
            r#"{"expr":"1","error":["T1006"]}"#,
            "error must be a JSON object",
        ),
        (r#"{"expr":"1","error":{}}"#, "missing field `code`"),
        (
            r#"{"expr":"1","error":{"code":"T1006","token":7}}"#,
            "invalid type",
        ),
        (
            r#"{"expr":"1","error":{"code":"T1006","code":"T2010"}}"#,
            "duplicate field `code`",
        ),
        (
            r#"{"expr":"'\\uD800'","result":"\uD800"}"#,
            "invalid fixture case",
        ),
        (r#"{"expr":"1","result":1} 2"#, "trailing characters"),
    ];
    for (fixture, message) in cases {
        let error = parse_test_cases(fixture, Path::new(".")).unwrap_err();
        assert!(
            error.contains(message),
            "{fixture}: expected {message:?}, got {error:?}",
        );
    }
}

#[test]
fn fixture_null_and_missing_values_keep_their_meaning() {
    let cases = parse_test_cases(
        r#"[
            {"expr":"$","dataset":null,"data":null,"result":null,"description":"inline null"},
            {"expr":"$","dataset":null,"undefinedResult":true},
            {"expr":"$n","bindings":{"n":null},"result":null,"timelimit":10000,"depth":3}
        ]"#,
        Path::new("."),
    )
    .unwrap();
    assert_eq!(cases.len(), 3);
    assert_eq!(cases[2].timelimit, Some(10_000));
    assert_eq!(cases[2].depth, Some(3));
    for case in &cases {
        let outcome = run_test_case(case);
        assert!(matches!(outcome, Outcome::Pass), "{case:?}: {outcome:?}");
    }
}

#[test]
fn ordered_fixture_checks_nested_object_key_order() {
    let cases = parse_test_cases(
        r#"[
            {"expr":"[{\"z\":1,\"a\":2}]","result":[{"z":1,"a":2}]},
            {"expr":"[{\"a\":2,\"z\":1}]","result":[{"z":1,"a":2}]},
            {"expr":"[{\"a\":2,\"z\":1}]","result":[{"z":1,"a":2}],"unordered":true}
        ]"#,
        Path::new("."),
    )
    .unwrap();
    assert!(matches!(run_test_case(&cases[0]), Outcome::Pass));
    match run_test_case(&cases[1]) {
        Outcome::Fail(detail) => {
            assert!(detail.contains(r#"expected: [{"z":1,"a":2}]"#));
            assert!(detail.contains(r#"actual:   [{"a":2,"z":1}]"#));
        }
        outcome => panic!("reordered keys passed: {outcome:?}"),
    }
    assert!(matches!(run_test_case(&cases[2]), Outcome::Pass));
}

#[test]
fn fixture_tokens_are_reported_after_matching_the_code() {
    let cases = parse_test_cases(
        r#"[
            {"expr":"$unknown()","code":"T1006","token":"reference"},
            {"expr":"$unknown()","error":{"code":"T1006","token":"reference"}},
            {"expr":"$unknown()","error":{"code":"T2010","token":"reference"}}
        ]"#,
        Path::new("."),
    )
    .unwrap();
    for case in &cases[..2] {
        match run_test_case(case) {
            Outcome::TokenMismatch { detail } => {
                assert!(detail.contains("error T1006"));
                assert!(detail.contains("fixture states token \"reference\""));
            }
            outcome => panic!("expected informational token difference, got {outcome:?}"),
        }
    }
    match run_test_case(&cases[2]) {
        Outcome::Fail(detail) => assert!(detail.contains("expected error T2010")),
        outcome => panic!("wrong code did not fail: {outcome:?}"),
    }
}

/// A fixture `timelimit` must be able to fail a case.
///
/// The watchdog hands the evaluator a cancellation flag; the trampoline and
/// the hot loops poll it, so a non-terminating expression unwinds instead of
/// hanging the suite. If the wiring is ever dropped, this test is what
/// notices (the runaway is still bounded by the trampoline's iteration cap,
/// so a broken watchdog fails here rather than hanging).
#[test]
fn timelimit_can_fail_a_runaway_case() {
    let tc = TestCase {
        expr: "( $inf := function($n){ $inf($n + 1) }; $inf(0) )".to_string(),
        input: Value::Undefined,
        expected: Expected::Result(Value::Number(0.0)),
        bindings: Vec::new(),
        unordered: false,
        timelimit: Some(1),
        depth: None,
    };
    match run_test_case(&tc) {
        Outcome::Fail(msg) => {
            assert!(msg.contains("exceeded timelimit"), "{msg}");
            assert!(msg.contains("evaluation returned D3001"), "{msg}");
        }
        other => panic!("timelimit not enforced: {other:?}"),
    }
}

#[test]
fn elapsed_timelimit_rejects_a_result_without_a_watchdog_thread() {
    let watchdog = Watchdog {
        done: Arc::new(AtomicBool::new(false)),
        limit_ms: 0,
        started: Instant::now(),
        budget: Duration::ZERO,
    };
    let result = Ok(Value::Number(2.0));
    match timelimit_failure(&watchdog, &result) {
        Some(Outcome::Fail(detail)) => assert!(detail.contains("exceeded timelimit of 0ms")),
        outcome => panic!("successful late evaluation was accepted: {outcome:?}"),
    }
}

#[test]
fn max_timelimit_leaves_a_fast_case_alone() {
    let tc = TestCase {
        expr: "1 + 1".to_string(),
        input: Value::Undefined,
        expected: Expected::Result(Value::Number(2.0)),
        bindings: Vec::new(),
        unordered: false,
        timelimit: Some(u64::MAX),
        depth: None,
    };
    assert!(matches!(run_test_case(&tc), Outcome::Pass));
}

/// Result comparison must distinguish "no value" from "the null value".
///
/// This is what `to_json()` could not do: it maps `Undefined`, `Null` and
/// every non-finite number to JSON `null`, so a fixture pinning `null`
/// silently accepted an `undefined` (and vice versa) at any depth.
#[test]
fn undefined_null_and_non_finite_are_distinct() {
    let cases: &[(Value, Value)] = &[
        (Value::Null, Value::Undefined),
        (Value::Null, Value::Number(f64::NAN)),
        (Value::Null, Value::Number(f64::INFINITY)),
        (Value::Undefined, Value::Number(f64::NEG_INFINITY)),
    ];
    let wrap = |v: &Value| Value::Array([v.clone()].into());
    for (a, b) in cases {
        assert!(!values_match(a, b, false), "{a:?} must not match {b:?}");
        assert!(!values_match(b, a, false), "{b:?} must not match {a:?}");
        // …and at depth, where a JSON-level comparison was just as blind.
        assert!(
            !values_match(&wrap(a), &wrap(b), false),
            "[{a:?}] must not match [{b:?}]"
        );
    }
    assert!(values_match(&Value::Null, &Value::Null, false));
    assert!(values_match(&Value::Undefined, &Value::Undefined, false));
    assert!(values_match(
        &Value::Number(f64::NAN),
        &Value::Number(f64::NAN),
        false
    ));
}

/// Numbers compare exactly.
///
/// The comparison this replaces accepted any two numbers within 1e-10
/// absolute — a tolerance nothing documented and, as the suite proves, no
/// case needs: all cases pass under exact equality. Exact ECMAScript number
/// output is a crate invariant, so a fixture that only matches within a
/// tolerance is a fixture pinning the wrong number.
#[test]
fn numbers_compare_exactly() {
    let one = Value::Number(1.0);
    for off in [1e-11, -1e-11, f64::EPSILON] {
        let near = Value::Number(1.0 + off);
        assert!(
            !values_match(&one, &near, false),
            "1.0 must not match {}",
            1.0 + off
        );
    }
    assert!(values_match(&one, &Value::Number(1.0), false));
    assert!(values_match(
        &Value::Number(-0.0),
        &Value::Number(0.0),
        false
    ));
}

/// Fixtures with lone surrogate escapes load through the ordinary path,
/// keeping their dataset, bindings and expectations.
///
/// The fallback loader this replaces re-derived the case from raw text: it
/// recognised only `expr` and `code`, dropped every binding, and picked the
/// input by looking for the literal string `dataset5` in the file.
#[test]
fn lone_surrogate_fixtures_load_faithfully() {
    for group in ["function-encodeUrl", "function-encodeUrlComponent"] {
        let path = testdata_dir()
            .join("groups")
            .join(group)
            .join("case002.json");
        let cases = load_test_cases(&path).unwrap_or_else(|error| panic!("{group}: {error}"));
        assert_eq!(cases.len(), 1, "{group}/case002.json must load one case");
        let tc = &cases[0];
        // The nested `error` object, not just a top-level `code`.
        assert!(
            matches!(&tc.expected, Expected::Error { code, .. } if code == "D3140"),
            "{group}: expectation lost, got {:?}",
            tc.expected
        );
        // The declared dataset, not a guess from a substring search.
        assert!(
            !tc.input.is_undefined(),
            "{group}: dataset5 was not loaded as input"
        );
        assert!(matches!(run_test_case(tc), Outcome::Pass));
    }
}

/// The surrogate re-escaping touches lone surrogates and nothing else.
#[test]
fn escape_lone_surrogates_is_surgical() {
    // Lone high and lone low surrogates get their backslash doubled, so the
    // JSONata lexer sees the escape and rejects it (D3140).
    assert_eq!(escape_lone_surrogates(r#""\uD800""#), r#""\\uD800""#);
    assert_eq!(escape_lone_surrogates(r#""\uDC00""#), r#""\\uDC00""#);
    // A well-formed pair is left alone, so it keeps decoding to the astral
    // character it denotes (U+1D11E).
    let pair = "\"\\uD834\\uDD1E\"";
    assert_eq!(escape_lone_surrogates(pair), pair);
    // …and the same character written literally survives byte-for-byte.
    assert_eq!(escape_lone_surrogates(r#""𝄞""#), r#""𝄞""#);
    // A literal backslash before `uD800` is not an escape and stays put.
    assert_eq!(escape_lone_surrogates(r#""\\uD800""#), r#""\\uD800""#);
    // Ordinary escapes, non-ASCII text and truncated input pass through.
    assert_eq!(escape_lone_surrogates(r#""a\nb\"c""#), r#""a\nb\"c""#);
    assert_eq!(escape_lone_surrogates("\"héllo → 🎉\""), "\"héllo → 🎉\"");
    assert_eq!(escape_lone_surrogates(r"\"), r"\");
}
