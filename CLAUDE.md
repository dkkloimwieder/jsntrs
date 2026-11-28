# CLAUDE.md

Project guide for agents working in this repository.

## What this is

jsntrs is a JSONata 2.x query and transformation engine in Rust
(`crates/jsntrs`). It builds for native targets and WebAssembly. It began as
a port of gnata, a Go implementation of JSONata. The Go code and original
development history live in the [gnata repository](https://github.com/dkkloimwieder/gnata).

The conformance harness requires all 3,163 cases to run and pass.
When you add cases, update `EXPECTED_CASE_TOTAL` in
`crates/jsntrs/tests/conformance.rs` by the number of cases you add.
See [the behavior catalog](docs/behaviors.md) and
[the sequence rules](docs/sequence-and-keep-array.md) for known language gaps.

## Commands (run at the workspace root)

The minimum supported Rust version is 1.100. The toolchain file selects
stable Rust, Clippy, and rustfmt. Run `rustup update stable` to install
the current stable release.
All Rust packages enable Clippy's pedantic group. CI treats warnings as errors.
CI runs Clippy and the command-line tests in each standalone Rust benchmark package.

```sh
cargo test --locked --workspace
cargo build --locked --workspace --release
cargo clippy --locked --workspace --release --all-targets -- -D warnings
cargo clippy --locked --workspace --release --all-targets --all-features -- -D warnings
cargo clippy --locked --manifest-path crates/jsntrs/fuzz/Cargo.toml --bins -- -D warnings
cargo fmt --all --check
cargo fmt --manifest-path crates/jsntrs/fuzz/Cargo.toml --all --check
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --all-features --no-deps
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --all-features --no-deps --document-private-items
cargo bench -p jsntrs                              # Criterion skips missing fixtures
rustup target add wasm32-unknown-unknown
cargo clippy --locked -p jsntrs --release --target wasm32-unknown-unknown --no-default-features --features regex-lite --lib -- -D warnings
cargo build --locked -p jsntrs --release --target wasm32-unknown-unknown --no-default-features --features regex-lite
./scripts/build-wasm.sh                            # optimized WASM build → pkg/
python3 -m http.server 8000                        # then open /playground.html
cd crates/jsntrs && cargo +nightly fuzz build
```

## Repo layout

- Root `Cargo.toml` is a virtual workspace (`crates/jsntrs`); **`[profile.*]`
  lives there** — cargo ignores profile sections in member manifests.
- `clippy.toml` / `rustfmt.toml` sit at the root (walk-up resolution covers
  the crate and fuzz).
- `testdata/` and `bench/` sit at the repo root: `tests/conformance.rs`
  reaches `../../testdata` from the crate, and `benches/{eval,parse}.rs`
  reach `../../bench` (missing fixtures skip with a notice; regenerate with
  `python3 bench/generate_fixtures.py`).
- `crates/jsntrs/fuzz/` is its own workspace (cargo-fuzz convention, own
  `Cargo.lock`). `bench/engines/*` are standalone packages excluded from the
  workspace (independent pins for competing engines).

## Architecture (as built)

- **AST**: index-based arena (`AstArena` = `Vec<Expr>` + `NodeId(u32)`), built
  by a hand-written Pratt parser; `process_ast` flattens `.` chains into paths
  and marks tail calls. `Expression` wraps the arena in an `Arc`: `Send + Sync`,
  cheap to clone — compile once, evaluate from any thread. Lambdas and transforms
  retain the arena that owns their function body so calls through `$eval` can
  use node IDs from the defining expression.
- **`Value`**: an enum with a tested 32-byte upper bound (see `value.rs`).
  Its size affects performance (Rc-wrapping experiments that grew it regressed
  benchmarks 12–40%). Strings are `CompactString` (inline
  ≤24 bytes; beat `Rc<str>` on cache locality in A/B tests), arrays/objects are
  `Rc<[Value]>` / `Rc<ObjectMap>` with copy-on-write via `Rc::make_mut`,
  functions are `Box<FunctionValue>`. Deliberately `!Send`: share the
  `Expression`, build input `Value`s per thread.
- **`Sequence`**: internal-only `Value` variant carrying the
  `keep_singleton` flag. `eval()` collapses it at the API
  boundary; it must never reach users.
- `Environment` pairs a lexical scope with the call counter and cancellation
  flag for the current evaluation. Scopes hold bindings and link to their parents.
  A returned function keeps the bindings from its definition and uses the limits
  of the evaluation that calls it. The per-thread registry in
  `evaluator/closure_scopes.rs` releases captured scopes when public environments
  and exported functions can no longer reach them. At interpreter scope exit,
  it can release self-bound lambdas early when the scope owns every alias. The
  trampoline checks again after releasing a tail-call target. Live aliases,
  descendant scopes, and other captures use boundary tracing.
  Dropping an independently exported lambda can release its sole captured scope
  without tracing live functions.
- `JsonataError` carries the code, token, value, message, and position.
  See `docs/behaviors.md` §2.0 for the origin and status of the codes.
  The evaluator returns errors through `Result`.
- **Recursion**: tail calls run through a trampoline over a `TailCall` value
  (max iterations = max call depth × 10,000); other deep recursion is covered
  by `stacker::maybe_grow` on native targets (wasm cannot grow its stack).
- **Fast paths**: `fast_path.rs` (simple path/tape evaluation) and
  `stdlib/hof_fast.rs` (lambda recognition for HOFs) bypass general dispatch.
  They must be semantics-preserving: `tests/differential.rs` and the fuzz
  targets compare them against the general path. When a pattern is ambiguous,
  don't lift it.
- **JSON**: simd-json parses input; a hand-rolled `write_json` emits compact
  output; serde_json (`arbitrary_precision` + `preserve_order`) is used only
  for pretty-printing and `serde_json::Value` interop; `ryu-js` gives exact
  ECMAScript `Number.toString()`. indexmap keeps object key order.
- **Datetime / encodings**: hand-rolled calendar math (no jiff/chrono);
  base64 and percent-encoding crates for the encoding builtins.
- **Regex**: `regex` (default) or `regex-lite` (small WASM builds) — at least
  one must be enabled (neither is a `compile_error!`); if both are, `regex`
  wins. Both are finite-automaton, no backtracking.
- **Public API**: the curated re-exports in `lib.rs`; all modules are
  `pub(crate)` except `wasm`, which stays public on wasm32 as the
  wasm-bindgen surface. The `#[doc(hidden)]` re-exports carry no stability
  guarantee and come in two tiers: type-reachability items (`FunctionValue`
  family, `Sequence`, AST types) are always present; the test/bench/fuzz
  hooks (`Parser`, `Lexer`, `register_all`, `eval`, …) additionally require
  the `internals` feature, enabled only by the self-referential
  dev-dependency, the fuzz crate, and `dhat-heap`.

## The target is the specification, not jsonata-js

jsntrs implements **JSONata as specified**. jsonata-js is evidence of what
a behavior is meant to be — never the authority. It has real bugs, and
reproducing one is a defect, not conformance. Authority, in order:

1. The JSONata language documentation (jsonata.org). See
   [the error-code provenance](docs/behaviors.md#20-what-the-specification-actually-requires-provenance)
   before treating a code as specified.
2. XPath 3.1 F&O for the picture-string builtins — §4.7.3 picture rules,
   §4.7.4 `analyse`, §4.7.5 formatting for `$formatNumber`, plus
   `format-integer` and `format-dateTime`.
3. ECMAScript for number → string.
4. `docs/spec.md` — a distillation of the *Go implementation*, so it
   describes an implementation, not independent authority.

When a probe shows jsonata-js doing something indefensible (a raw JS
`TypeError`, mutated shared state, `String.slice` wrap-around, an
index-base error), the default is to **decline to port it** and record a
deviation note in `docs/spec.md`. `testdata/` was seeded from jsonata-js's
own suite, so a green run does **not** prove spec-correctness: where an
inherited case pins an implementation artifact, re-derive the expectation
from the spec and change the case.

The test harness enforces the error codes in fixtures and reports token
differences as advisory. Error tokens are optional. For example, the
reference parser can report an AST node type such as `path` or `function`
for `S0217`. Keep the tokens the engine emits accurate. Leave token
expectations out of new cases.

When you change an inherited case, say so in the case — add a `divergence`
note giving the reason and the spec citation:

```json
"divergence": "jsonata-js indexes the active character in the whole picture;
               XPath 3.1 F&O §4.7.4 indexes it within the sub-picture"
```

The harness ignores unknown fields, so this is a note for the next reader,
not a mechanism. It just has to be there: an edited fixture with no note is
indistinguishable from a corrupted import. Groups named `rust-*` were
written here and were never upstream.

## Behavioral invariants (DO NOT VIOLATE)

Cite these by **ID**, never by position. The list has been renumbered before,
and every citation written as "invariant #N" silently came to point at the
wrong entry (jsntrs-7mc.3). IDs are stable; inserting a rule cannot break them.

1. **INV-EQ-UNDEF** — `undefined = undefined` → `false`; `null = null` → `true`
2. **INV-SEQ-COLLAPSE** — Sequence collapse: 0 items → undefined, 1 →
   unwrapped (unless keep-singleton), >1 → array
3. **INV-PATH-AUTOMAP** — Field access on arrays auto-maps and flattens
4. **INV-KEY-ORDER** — Object key insertion order is preserved through all
   operations
5. **INV-NUM-TOSTRING** — Number output matches JS `Number.toString()`;
   `$round` is half-to-even
6. **INV-BOOL-COERCE** — Boolean coercion: `"0"` truthy, `""` falsy,
   `"false"` truthy
7. **INV-SORT-STABLE** — Sort is stable; nils sort after non-nils
8. **INV-EVAL-COUNTER** — `$eval()` shares the call counter with its parent
   evaluation

## Conventions

- Lint suppressions use `#[expect(...)]`, with a `reason` when non-obvious;
  tests may unwrap/panic (see `clippy.toml`). Keep `cargo fmt --check` clean.
- **Builtin doc comments**: a `stdlib::*::fn_*` entry point does *not* need a
  `///` restating what the builtin does. That contract is `docs/spec.md` §5,
  keyed by builtin name, and a per-function paraphrase is a second source of
  truth that drifts — this file's own history is the evidence. Comment the
  *non-obvious choice* instead (why this code, why this reading of the
  picture rules, which issue settled it), and cite the section or issue that
  settled it. `stdlib/regex.rs` and `stdlib/datetime.rs` are the pattern.
- **Cite code by symbol, not by line number.** `stdlib::array::fn_append`
  survives a refactor; `array.rs:24-46` silently starts pointing at something
  else. Line ranges in `docs/` were the single largest source of doc drift
  found in the 2026-08-14 audit.
- Gate performance changes with a same-session A/B (saved criterion baselines
  drift); gate correctness changes on the conformance suite.

## Issue tracking

Current work uses `bd` (beads) with the `jsntrs-` prefix. `gnata-XXX.N` IDs
in doc comments are historical citations of closed issues in the original
combined repo's tracker — do not rename them.

## References

- `docs/spec.md` describes the Go implementation and records known differences
  in jsntrs.
- `docs/sequence-and-keep-array.md` — sequences, singleton collapse and the
  `[]` flag, derived from the language documentation with every rule quoted;
  ranks **above** `docs/spec.md`, and names the rules jsntrs does not yet obey
- `docs/behaviors.md` — truth tables, error codes, equality rules
- `docs/migration-hazards.md` — Go→Rust pitfalls encountered in the port
- `docs/rust-migration-plan.md` — **historical**: the original plan; several
  decisions changed during implementation. Where it disagrees with the code
  or this file, the code wins.
- Go source references in `docs/` use paths relative to the gnata repository.
- Test suite: `testdata/groups/` (179 groups) + `testdata/datasets/`
- `testdata/oracles/` holds recorded answers from another engine as
  evidence for a builtin; the harness does not read it
- Benchmarks: `bench/README.md` (engines, methodology, fixture regeneration)
- JSONata language: https://jsonata.org


<!-- BEGIN BEADS INTEGRATION v:1 profile:minimal hash:970c3bf2 -->
## Beads Issue Tracker

This project uses **bd (beads)** for issue tracking. Run `bd prime` to see full workflow context and commands.

### Quick Reference

```bash
bd ready              # Find available work
bd show <id>          # View issue details
bd update <id> --claim  # Claim work
bd close <id>         # Complete work
```

### Rules

- Use `bd` for ALL task tracking — do NOT use TodoWrite, TaskCreate, or markdown TODO lists
- Run `bd prime` for detailed command reference and session close protocol
- Use `bd remember` for persistent knowledge — do NOT use MEMORY.md files

**Architecture in one line:** issues live in a local Dolt DB; sync uses `refs/dolt/data` on your git remote; `.beads/issues.jsonl` is a passive export. See https://github.com/gastownhall/beads/blob/main/docs/SYNC_CONCEPTS.md for details and anti-patterns.

## Agent Context Profiles

The managed Beads block is task-tracking guidance, not permission to override repository, user, or orchestrator instructions.

- **Conservative (default)**: Use `bd` for task tracking. Do not run git commits, git pushes, or Dolt remote sync unless explicitly asked. At handoff, report changed files, validation, and suggested next commands.
- **Minimal**: Keep tool instruction files as pointers to `bd prime`; use the same conservative git policy unless active instructions say otherwise.
- **Team-maintainer**: Only when the repository explicitly opts in, agents may close beads, run quality gates, commit, and push as part of session close. A current "do not commit" or "do not push" instruction still wins.

## Session Completion

This protocol applies when ending a Beads implementation workflow. It is subordinate to explicit user, repository, and orchestrator instructions.

1. **File issues for remaining work** - Create beads for anything that needs follow-up
2. **Run quality gates** (if code changed) - Tests, linters, builds
3. **Update issue status** - Close finished work, update in-progress items
4. **Handle git/sync by active profile**:
   ```bash
   # Conservative/minimal/default: report status and proposed commands; wait for approval.
   git status

   # Team-maintainer opt-in only, unless current instructions forbid it:
   git pull --rebase
   bd dolt push
   git push
   git status
   ```
5. **Hand off** - Summarize changes, validation, issue status, and any blocked sync/commit/push step

**Critical rules:**
- Explicit user or orchestrator instructions override this Beads block.
- Do not commit or push without clear authority from the active profile or the current user request.
- If a required sync or push is blocked, stop and report the exact command and error.
<!-- END BEADS INTEGRATION -->
