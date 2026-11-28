# Expected Behaviors Catalog

This catalog starts from the Go implementation and records current jsntrs
behavior where indicated. Use the language sources listed in
[the project guide](../CLAUDE.md#the-target-is-the-specification-not-jsonata-js)
to resolve questions about the specification.

---

## 1. Type Coercion Rules

### 1.1 Boolean Coercion (`ToBoolean`)

Source: `internal/evaluator/value.go:146-177`

| Input | Type | Result | Notes |
|---|---|---|---|
| `nil` | undefined | `false` | |
| `Null` | null | `false` | |
| `true` | bool | `true` | |
| `false` | bool | `false` | |
| `""` | string | `false` | empty string |
| `"0"` | string | `true` | non-empty string |
| `"false"` | string | `true` | non-empty string |
| `"hello"` | string | `true` | |
| `0` | float64 | `false` | |
| `0.0` | float64 | `false` | |
| `-0` | float64 | `false` | Go treats -0.0 == 0.0 |
| `1` | float64 | `true` | |
| `-1` | float64 | `true` | |
| `NaN` | float64 | `true` | NaN != 0, so truthy |
| `json.Number("0")` | json.Number | `false` | |
| `json.Number("1")` | json.Number | `true` | |
| `{}` (empty) | OrderedMap | `false` | Len() == 0 |
| `{"a":1}` | OrderedMap | `true` | Len() > 0 |
| `{}` (empty) | map[string]any | `false` | len() == 0 |
| `[]` | []any | `false` | len 0 |
| `[false]` | []any | `false` | len 1 -> recurse on element |
| `[0]` | []any | `false` | len 1 -> recurse on element |
| `[""]` | []any | `false` | len 1 -> recurse on element |
| `[true]` | []any | `true` | len 1 -> recurse on element |
| `[false, false]` | []any | `false` | len > 1 -> ANY truthy |
| `[false, true]` | []any | `true` | len > 1 -> ANY truthy |
| `[0, 0]` | []any | `false` | |
| `[0, 1]` | []any | `true` | |
| `*Sequence` | Sequence | recurse | CollapseSequence then ToBoolean |

**The non-finite rows above describe gnata, not jsntrs** (jsntrs-qr9, wave 8).
`NaN` is listed as `true` on the reasoning "NaN != 0, so truthy", and `Infinity`
has no row at all. jsntrs answers neither: `$boolean(0/0)` is **`false`** and
`$boolean(1/0)` **raises D1001**. It reaches that by the reference's route —
`isNumeric()` is a *type test* that returns false for NaN (so NaN misses the
numeric branch entirely and falls through to the `false` default) and throws
D1001 for Infinity (jsonata 2.2.2 `jsonata.js:7491-7504`). The same test is why
`[1,2,3][1/0]` is fatal while `1/0 > 5` is `true`: only the first type-tests the
value.

**The documentation is not silent about the Infinity half, and jsntrs
contradicts it** (**jsntrs-vmr**). /boolean-functions publishes the `$boolean`
cast table, and its two number rows are "number: 0 → `false`" and "number:
non-zero → `true`". Infinity is a non-zero number, so the table entails
`$boolean(1/0)` = `true`, where jsntrs raises D1001 — and so does jsonata
2.2.2, which means both engines diverge from the documented table rather than
one copying the other. The table does **not** address `NaN`, so
`$boolean(0/0)` = `false` remains genuinely unsettled.

What is undocumented is the *route*: /numeric-operators says only that `/`
"divides the RHS into the LHS to produce the numerical quotient. It is an
error if either operand is not a number" — nothing about a result that is not
finite. The shape is pinned, with that provenance in each case, in
`testdata/groups/rust-subscript-numeric-index/`.

### 1.2 Number Coercion (`$number` function)

Source: `functions/numeric_funcs.go`

| Input | Type | Result | Notes |
|---|---|---|---|
| `true` | bool | `1` | |
| `false` | bool | `0` | |
| `"123"` | string | `123` | |
| `"12.5"` | string | `12.5` | |
| `"-3"` | string | `-3` | |
| `"1e5"` | string | `100000` | scientific notation |
| `"0x1F"` | string | `31` | hex prefix supported |
| `" 42 "` | string | `42` | leading/trailing whitespace tolerated |
| `"123abc"` | string | error D3030 | non-numeric suffix |
| `""` | string | error D3030 | empty string |
| `null` | null | error T0410 | type mismatch |
| `[]` | array | error T0410 | type mismatch |
| `{}` | object | error T0410 | type mismatch |
| `42` | number | `42` | identity |
| `nil` | undefined | undefined | returns nil (signature propagation) |

### 1.3 String Coercion (`stringifyValue`)

Source: `stringifyValue` in Go and `Value::stringify` in jsntrs.

| Input | Type | Result | Notes |
|---|---|---|---|
| `nil` | undefined | `""` | empty string |
| `"hello"` | string | `"hello"` | identity |
| `42` | float64 | `"42"` | via FormatFloat |
| `3.14` | float64 | `"3.14"` | |
| `1e20` | float64 | `"100000000000000000000"` | decimal (< 1e21) |
| `1e21` | float64 | `"1e+21"` | scientific (>= 1e21) |
| `1e-7` | float64 | `"1e-7"` | scientific |
| `5e-7` | float64 | `"5e-7"` | jsntrs uses scientific notation below `1e-6` |
| `1e-6` | float64 | `"0.000001"` | decimal |
| `NaN` | float64 | error **D3001** | Go said `"null"`; see below |
| `Inf` | float64 | error **D3001** | Go said `"null"`; see below |
| `true` | bool | `"true"` | |
| `false` | bool | `"false"` | |
| `Null` | null | `"null"` | JSON marshaled |
| `[1,2]` | []any | `"[1,2]"` | JSON marshaled (no HTML escape) |
| `{"a":1}` | OrderedMap | `{"a":1}` | JSON marshaled, preserves key order |
| `[Inf]` | []any | error **D1001** | *contains* `Inf` — matches jsonata 2.2.2 |
| `{"a":Inf}` | OrderedMap | error **D1001** | *contains* `Inf` — matches jsonata 2.2.2 |
| `[NaN]` | []any | error **D1001** | **deviation** — jsonata 2.2.2 gives `"[null]"` |
| `{"a":NaN}` | OrderedMap | error **D1001** | **deviation** — jsonata 2.2.2 gives `{"a":null}` |

**Non-finite numbers (corrected against jsonata 2.2.2, jsntrs-x0y).** The Go
reference formatted `Inf`/`NaN` as `"null"` here, but jsonata-js defines both
`$string` and `&` through one `string()` function
(`jsonata.js:1484-1490`) that throws **D3001** on a *bare* non-finite number —
`NaN` and `±Infinity` alike, since the guard is `!isFinite(arg)`. jsntrs
follows it: `1/0 & ''`, `(0/0) & ''`, `$string(1/0)` and `$string(0/0)` are
all D3001. The split is implemented once, in
`Value::stringify`/`stringify_into`, so the operator and the function cannot
disagree.

A *composite* that merely contains a non-finite number takes the
`JSON.stringify` path instead, and there the two engines part company —
**a documented, deliberate deviation, not a bug to be read as spec**:

| composite member | jsonata 2.2.2 | jsntrs |
|---|---|---|
| `Infinity` / `-Infinity` | **D1001** | **D1001** |
| `NaN` | member serialized as `null` (`"[null]"`) | **D1001** |

The reference's replacer calls `isNumeric` on every value, and `isNumeric`
(`jsonata.js:7491-7503`) returns `false` for `NaN` *without* throwing —
`isNum = !isNaN(n)` is already false, so the `!isFinite` throw is never
reached — leaving `JSON.stringify`'s own rule (non-finite numbers serialize
as `null`) to produce `"[null]"`. Only `Infinity` reaches the throw, which is
why the reference's composite rule is about `Infinity` alone. jsntrs's
`contains_non_finite` does not make that distinction and raises D1001 for
either. The behaviour is deliberately left as-is: it is the older, stricter
rule inherited from the port, refusing to emit a `null` that silently
destroys a NaN, and no conformance case in the suite depends on the
reference's answer. Anything relying on `$string`/`&` of a NaN-bearing
composite must expect D1001 here.

### 1.4 Number Formatting (`FormatFloat`)

The table describes the historical Go helper `FormatFloat` in
`internal/evaluator/eval_helpers.go`.

| Condition | Format | Example |
|---|---|---|
| `NaN` or `Inf` | `"null"` | `NaN` -> `"null"` |
| `abs(n) == 0` | `"0"` | `0.0` -> `"0"` |
| `5e-7 <= abs(n) < 1e21` | decimal | `0.0000005` -> `"0.0000005"` |
| `abs(n) < 5e-7` | scientific | `1e-8` -> `"1e-8"` |
| `abs(n) >= 1e21` | scientific | `1e21` -> `"1e+21"` |
| scientific exponent | cleaned | `"1e+21"` (no leading zeros in exponent) |

jsntrs stores numbers as `Value::Number(f64)`. JSON decoders convert numbers
to `f64` at input. An integer beyond 2^53 can lose precision.
`Value::write_json` uses `ryu-js` for exact ECMAScript decimal rendering.
The decimal range for nonzero magnitudes is `1e-6 <= abs(n) < 1e21`.
`$string` and `&` first round non-integral numbers to 15 significant digits.
See [ECMAScript Number::toString](https://tc39.es/ecma262/#sec-numeric-types-number-tostring)
and [the builtin details](spec.md#521-string-string_funcsgo17).

*Go reference:* the Go engine kept a second numeric type, `json.Number`, whose `FormatNumber` returned plain integers and decimals **verbatim** (converting to float64 only when the raw string contained `e` or `E`) to preserve precision beyond 2^53. That path was deliberately not ported.

---

## 2. Error Code Catalog

### 2.0 What the specification actually requires (provenance)

The JSONata language documentation has no error-code catalog. The
2.2-era source audit found six codes. It identified S0217 as the only
one that the documentation attached to a language rule in that version.

- **S0217** is the static error for a parent location that the compiler
  cannot determine. In jsntrs, `parser::process::check_parent_context`
  rejects a `%` outside a navigating position at compile time. For example,
  `false ? % : 1` fails to compile. A `%` in a navigating position can still
  raise S0217 at evaluation time. See [JSONata's parent operator](https://docs.jsonata.org/path-operators#-parent)
  and [the remaining parent analysis gaps](spec.md#deviation-s0217-is-a-static-error-jsntrs-8kn).
- **S0202** and **T1006** — named only inside two *illustrative* error
  objects (Embedding and Extending JSONata). They show shape, not law.
- **D1011**, **D1012**, **D2015** — the Configuring Guardrails page,
  which opens *"This page contains information relating to the JavaScript
  reference implementation of JSONata, and not the JSONata expression
  language itself."* These are options of that implementation
  (`stack`, `timeout`, `sequence`), not language codes. jsntrs implements
  none of them: its depth cap reports **U1001** and its cancellation flag
  reports **D3001**.

The 2.3.0 language guide specifies D1014 when a transform location
selects a function or an object outside the copied document.
[Transform operator](https://docs.jsonata.org/other-operators)

For the remaining inherited codes, consult the `errorCodes` table in the
version of jsonata-js under comparison. The tables below describe the
codes that jsntrs emits.

### 2.0.1 What an error carries

The documentation specifies the error object only by example. For a parse
error it shows

```
{ code: "S0202", stack: "...", position: 16, token: "}", value: "]",
  message: "Syntax error: expected ']' got '}'" }
```

and for a run-time error

```
{ code: "T1006", stack: "...", position: 14, token: "notafunction",
  message: "Attempted to invoke a non-function" }
```

(Embedding and Extending JSONata, `jsonata(str[, options])` and
`expression.evaluate(...)`). Both are introduced with *"for example"*.
There is **no normative statement anywhere in the documentation that an
error must carry a token, nor any rule for what a token's value should
be.** `JsonataError.token` is therefore a compatibility nicety with no
spec claim behind it, and no expectation should be re-derived from it.

Two consequences jsntrs holds to:

1. jsntrs attaches a token only where it names something that appears in
   the source: an operator (`+`, `<=`, `&`, `..`, `@`), the name a call
   site invokes (`abs`, `map`, `substring`), a variable name (`x`, `B`),
   or a literal (`1e1000`). All 92 pinned `token` expectations in
   `testdata/` are of that kind — but see the `and`/`or` exception below:
   *appears in the source* is weaker than *names what went wrong*.
2. jsntrs does **not** reproduce the reference's AST-label tokens. For
   S0217, jsonata 2.2.2 reports `token: "parent"` for `%`, `token:
   "path"` for `%.a` and `token: "function"` for `$foo(%)` — the parser's
   enclosing *node type*, not a source token. jsntrs leaves the S0217
   token empty. Do not port those.

**Where the tokens come from, and the one place they are wrong.** 55 of the
92 sit in `rust-error-tokens`; the wave-8 audit (jsntrs-qr9) re-probed every
one against jsonata 2.2.2 and found all 55 byte-identical to it. That group
is therefore a compatibility mirror, not a derivation — which is fine for a
field the suite reports rather than enforces, and is why it may not grow.

The mirror carries one reference defect. `evaluateBinary` wraps the *whole*
of an `and`/`or` — including the deferred right operand — in a try whose
catch assigns `err.token = op` unconditionally (jsonata 2.2.2
`jsonata.js:3917-3924`), so an error raised inside the right operand loses
its own attribution: `false or $abs('x')` is `T0410` token `"or"`, and
`true and 1/0` is `D1001` token `"and"`. jsntrs reproduces this in
`evaluator/binary.rs::with_op_token`. Both tokens do name something in the
source, so consequence 1 above holds literally, but neither names the
construct that raised the error. The documentation supplies no rule to
re-derive them from, so they stay pinned with a note in the case
(`rust-error-tokens/case024`-`case026`) rather than being guessed at.

jsonata-js 2.3.0 preserves the operand's error token in these cases.
The fixtures and the comparison above record 2.2.2 behavior.
[jsonata-js 2.3.0 release notes](https://github.com/jsonata-js/jsonata/releases/tag/v2.3.0)

### 2.1 Syntax/Lexer Errors (S0xxx)

| Code | Trigger | Notes |
|---|---|---|
| S0101 | Unterminated string literal | |
| S0102 | Invalid number literal | |
| S0103 | Unsupported escape sequence in a string | |
| S0104 | `\u` not followed by four hex digits | |
| S0105 | Unterminated backtick-quoted name | |
| S0106 | Unclosed block comment `/*` | |
| S0107 | A template ends before its matching closing delimiter | Inherited code for a syntax error described in JSONata 2.3.0. |
| S0108 | A template contains an unescaped `}` in its literal text | Inherited code for a syntax error described in JSONata 2.3.0. |
| S0201 | Syntax error at a token; also "unexpected end of expression" for a truncated prefix (`a[`, `a.b.`, `$a := `) | reference reports S0203/S0207 for those three |
| S0202 | Expected token `X`, got `Y` | |
| S0203 | Expected `X` before end of expression | |
| S0204 | Malformed array constructor (`[1,2` with no `]`) | reference reports S0203; its S0204 means "unknown operator" |
| S0207 | Nothing follows an infix operator (`1 + `) | |
| S0208 | Function-definition parameter is not a `$variable` | |
| S0209 | Predicate follows a grouping expression in a step | |
| S0210 | More than one grouping expression in a step | |
| S0211 | Symbol cannot be used as a unary/prefix operator | *not* "invalid regex grouping" — earlier revisions of this file said so |
| S0212 | Left side of `:=` is not a `$variable` | token left empty; reference names the offending LHS |
| S0213 | Literal value used as a step in a path | |
| S0214 | Right side of `@`/`#` is not a variable name | |
| S0215 | Context variable binding must precede predicates on a step | |
| S0216 | Context variable binding must precede the order-by clause | |
| S0217 | `%` cannot be resolved to a parent | Compile-time rejection outside a navigating position. Some expressions still raise it at evaluation time. See §2.0. |
| S0301 | Empty regex literal | |
| S0302 | Invalid regex flag / unterminated regex | |
| S0401 | Type parameters applied to something other than a function or array | |
| S0402 | Malformed function signature (union group, content type) | |

jsntrs never emits **S0205** or **S0206**. An earlier revision of this
file listed S0206 as "unmatched bracket/paren"; in the inherited catalog
S0206 is "Unknown expression type" and jsntrs has no site for it.

### 2.2 Type Errors (T0xxx, T1xxx, T2xxx)

| Code | Trigger | Notes |
|---|---|---|
| T0410 | Argument `N` does not match the function signature; also arity violations | the general-purpose argument error |
| T0411 | Context value is not compatible with argument `N` | only for focus-substituted calls (`5.$uppercase()`) |
| T0412 | Argument `N` must be an array of `<type>` | also `$merge(1)` — a bare value is the one-element sequence, so it is the same condition as `$merge([1])` |
| T1003 | Object key expression did not evaluate to a string | |
| T1005 | Invoking a name bound as a function but written without `$` | the "did you mean `$x`?" variant |
| T1006 | Attempted to invoke a non-function | the generic variant; documented shape (§2.0.1) |
| T1007 | Partially applying a name bound without `$` | the "did you mean `$x`?" variant |
| T1008 | Attempted to partially apply a non-function | the generic variant, including `$undefinedvar(?)` |
| T1010 | Custom matcher returns an invalid match or continuation | Applies to `$contains`, `$split`, `$match`, and `$replace`. See §4.10.7 of [the Go and Rust behavior reference](spec.md#4107-calling-a-matcher-function). |
| T2001 | Left operand of an arithmetic operator is not a number | |
| T2002 | Right operand of an arithmetic operator is not a number | |
| T2003 | Left side of `..` is not an integer | |
| T2004 | Right side of `..` is not an integer | |
| T2006 | Right side of `~>` is not a function | |
| T2007 | Order-by comparison of mismatched types | |
| T2008 | Order-by expression is neither numeric nor string | |
| T2009 | Comparison operands are of different types | |
| T2010 | Comparison operands are neither numeric nor string | |
| T2011 | Transform insert/update clause did not evaluate to an object | |
| T2012 | Transform delete clause is not a string or array of strings | |

### 2.3 Domain/Runtime Errors (D1xxx, D2xxx, D3xxx)

| Code | Trigger | Notes |
|---|---|---|
| D1001 | Non-finite arithmetic result (`1e308 * 10`) | `/` is exempt: `5/0` yields Infinity and errors only when consumed |
| D1002 | Unary minus on a non-numeric value, or a direct call to an invalid regex literal | The regex case includes `~>` and extends the inherited meaning. |
| D1004 | `$replace` pattern matches a zero-length string | Applies to regex and custom matchers. |
| D1009 | Two key definitions evaluate to the same key | |
| D1014 | A transform location selects a function or an object outside the copied document | Specified in JSONata 2.3.0. |
| D2014 | `..` would allocate more than 1e7 elements | |
| D3001 | Bare non-finite number cast to a string, modulo by zero, cancellation, or a transform copy larger than 10,000,000 values | See §2.4 for jsntrs limits. |
| ~~D3006~~ | *Retired 2026-08-15 (jsntrs-89k).* Was raised for a missing required argument by `$not`, `$eval`, `$formatNumber`, `$formatInteger`, `$parseInteger` and `$match`. It appeared in no catalog and in no documentation, and nothing pinned it, so those six sites now raise **T0410** like the other twenty. |
| D3010 | `$replace` empty pattern; invalid regex to `$contains`/`$split`; malformed `$base64decode`; **also** `$append`/`$pad` size caps | the size caps are jsntrs-local guardrails |
| D3011 | `$replace` fourth argument is a negative number | Zero is allowed. A value of the wrong type raises T0410. |
| D3012 | `$replace` replacement value is not a string | |
| D3020 | `$split` third argument is a negative number | Zero is allowed. A value of the wrong type raises T0410. |
| D3030 | `$number` cannot cast the value | |
| D3050 | `$reduce` function takes fewer than two arguments | |
| D3060 | `$sqrt` of a negative number | |
| D3061 | `$power` result cannot be represented as a JSON number | documented condition: Numeric Functions, `$power` |
| D3070 | Single-argument `$sort` on mixed types | |
| D3080–D3093 | `$formatNumber` picture-string validation | one code per XPath 3.1 F&O §4.7.3 rule |
| D3100 | `$formatBase` radix outside 2..36 | documented condition: Numeric Functions, `$formatBase` |
| D3110 | `$toMillis` argument is not an ISO 8601 timestamp | |
| D3120 | Syntax error in the expression passed to `$eval` | |
| D3121 | Dynamic error in `$eval`; also `$eval` nesting depth exceeded | |
| D3130 | Unsupported `format-integer` sequence | |
| D3131 | Decimal digit pattern mixes digit groups | |
| D3132 | Unknown component specifier in a date/time picture | |
| D3133 | `name` modifier applied to something other than months/days | |
| D3134 | Timezone specifier has more than four digits | |
| D3135 | No matching `]` in a date/time picture | |
| D3136 | Picture is missing specifiers needed to parse the timestamp | |
| D3137 | `$error()`, invalid regex in `$match` or `$replace`, or some integer and date formatting or parsing failures | `$error()` passes through the supplied message. |
| D3138 | `$single` matched more than one result | |
| D3139 | `$single` matched nothing | |
| D3140 | Malformed URL to `$decodeUrl`/`$decodeUrlComponent`; **also** an unpaired surrogate in a `\uXXXX` string escape | the lexer use sits outside the inherited definition |
| D3141 | `$assert` | message passthrough |

### 2.4 Non-language codes

| Code | Trigger | Notes |
|---|---|---|
| U1001 | Lambda call depth exceeds `DEFAULT_MAX_CALL_DEPTH` (100), tail calls exceed depth × 10,000 iterations, or a transform copy exceeds 1,000 nested containers | jsntrs resource limit. The reference uses D1011 for its stack guardrail. |
| D3001 | Evaluation cancelled via the cancellation flag | the documented analogue is D1012 ("Evaluation timeout"), on a page that disclaims being the language |
| D0000 | Invalid JSON input, out-of-range index in `StreamEvaluator::replace` or `remove`, or an internal invariant violation | jsntrs API and internal error code. |

---

## 3. Equality Semantics

Source: `internal/evaluator/value.go:190-244`

### 3.1 DeepEqual Truth Table

| Left | Right | `=` Result | Notes |
|---|---|---|---|
| `undefined` | `undefined` | `false` | Both nil -> false (not true!) |
| `undefined` | `null` | `false` | nil = anything -> false |
| `undefined` | `42` | `false` | nil = anything -> false |
| `null` | `null` | `true` | Both IsNull -> true |
| `null` | `undefined` | `false` | right is nil -> false |
| `true` | `true` | `true` | |
| `true` | `false` | `false` | |
| `true` | `1` | `false` | No type coercion in equality |
| `1` | `1.0` | `true` | Same float64 |
| `1` | `json.Number("1")` | `true` | normalizeNumber converts to float64 |
| `"abc"` | `"abc"` | `true` | |
| `"abc"` | `"ABC"` | `false` | Case-sensitive |
| `[]` | `[]` | `true` | Empty arrays equal |
| `[1,2]` | `[1,2]` | `true` | Element-wise |
| `[1,2]` | `[2,1]` | `false` | Order matters |
| `{}` | `{}` | `true` | Empty objects equal |
| `{"a":1}` | `{"a":1}` | `true` | Key-value comparison |
| `{"a":1,"b":2}` | `{"b":2,"a":1}` | `true` | Key order irrelevant for equality |
| `{"a":1}` | `{"a":2}` | `false` | |
| `[1]` | `1` | `false` | Array != scalar |

### 3.2 Inequality (`!=`)

Same nil-check as `=`: if either operand is `undefined`, result is `false` (not `true`).

```
undefined != undefined  -> false  (NOT true!)
undefined != 42         -> false  (NOT true!)
null != null            -> false
1 != 2                  -> true
```

### 3.3 Comparison Operators (`<`, `<=`, `>`, `>=`)

Source: `internal/evaluator/eval_helpers.go:104-156`

| Left | Right | Behavior |
|---|---|---|
| `undefined` | anything | `undefined` (nil) |
| anything | `undefined` | `undefined` (nil) |
| number | number | Numeric comparison |
| string | string | Lexicographic comparison |
| number | string | Error T2009 |
| string | number | Error T2009 |
| non-num/str | anything | Error T2010 (checked on left first) |
| anything | non-num/str | Error T2010 |

---

## 4. Binary Operator Behaviors

Source: `internal/evaluator/eval_binary.go`

### 4.1 Arithmetic (`+`, `-`, `*`, `/`, `%`, `**`)

| Left | Right | Result | Notes |
|---|---|---|---|
| number | number | computed | Normal arithmetic |
| `undefined` | number | `undefined` | nil propagation |
| number | `undefined` | `undefined` | nil propagation |
| `undefined` | `undefined` | `undefined` | nil propagation |
| `null` | number | Error T2002 | null is not a number |
| string | number | Error T2001 | string is not a number |
| number | `0` (division) | `Inf` | No error at division site |
| number | `0` (modulo) | Error D3001 | Modulo by zero |
| number | number (overflow) | Error D1001 | Result is Inf/NaN |

Division by zero: produces `Inf` which propagates without error at the division site. Downstream operations (like `$string(1/0)`) may then produce domain errors.

### 4.2 String Concatenation (`&`)

| Left | Right | Result |
|---|---|---|
| `"a"` | `"b"` | `"ab"` |
| `"a"` | `42` | `"a42"` |
| `42` | `"b"` | `"42b"` |
| `undefined` | `"b"` | `"b"` (nil -> "") |
| `"a"` | `undefined` | `"a"` (nil -> "") |
| `[1,2]` | `"x"` | `"[1,2]x"` |

Both sides coerced via `stringifyValue`.

### 4.3 Short-Circuit Operators

| Operator | Left Behavior | Right Behavior |
|---|---|---|
| `and` | If `ToBoolean(left)` is false, return `false` immediately | Only evaluated if left is truthy |
| `or` | If `ToBoolean(left)` is true, return `true` immediately | Only evaluated if left is falsy |
| `?:` (elvis) | If `ToBoolean(left)` is true, return `left` (the value, not boolean) | Only evaluated if left is falsy |
| `??` (coalesce) | If `left != nil`, return `left` | Only evaluated if left is nil/undefined |

Key difference between `?:` and `??`:
- `?:` checks truthiness (false, 0, "" are falsy)
- `??` only checks for undefined (null is NOT undefined, so `null ?? "default"` returns `null`)

### 4.4 `in` Operator

Source: `eval_helpers.go:194-215`

`elem in collection` checks if `elem` is contained in `collection` using `DeepEqual`:
- If `collection` is `[]any`: checks each element
- If `collection` is `*Sequence`: checks each value
- If `collection` is a scalar: checks if `DeepEqual(collection, elem)`
- If `collection` is `nil`: returns `false`

### 4.5 Range Operator (`..`)

Source: `internal/evaluator/eval_range.go`

- Both operands must be integers (T2003/T2004 if not)
- Max 10,000,000 elements (D2014)
- `1..5` produces `[1, 2, 3, 4, 5]` (inclusive both ends)
- `5..1` produces nothing (undefined); wrapped in an array constructor, `[5..1]` evaluates to `[]`. The range operator never counts down.

---

## 5. Auto-Mapping Behaviors

Source: `internal/evaluator/eval_helpers.go:241-308`

When `evalName` encounters an `[]any` input, it maps the field lookup across elements:

### 5.1 Basic Auto-Mapping

```
Input: [{"a": 1}, {"a": 2}, {"a": 3}]
Expression: a
Result: [1, 2, 3]
```

### 5.2 Nested Array Flattening

```
Input: [{"a": [1, 2]}, {"a": [3]}]
Expression: a
Result: [1, 2, 3]  (flattened, NOT [[1,2],[3]])
```

Inner arrays from field lookups are flattened into the result sequence.

### 5.3 Missing Fields

```
Input: [{"a": 1}, {"b": 2}, {"a": 3}]
Expression: a
Result: [1, 3]  (elements without "a" are skipped)
```

### 5.4 Empty Array Edge Case

```
Input: [{"a": []}, {"a": []}]
Expression: a
Result: []  (empty array, NOT undefined)
```

When at least one element had the field defined (even as empty), return `[]` rather than `nil`. This ensures `$exists(arr.a)` returns `true`.

### 5.5 All Missing

```
Input: [{"b": 1}, {"c": 2}]
Expression: a
Result: undefined (nil)
```

No elements had the field -> return undefined.

### 5.6 Singleton Unwrap

```
Input: [{"a": 1}]
Expression: a
Result: 1  (unwrapped, not [1])
```

Single-element sequences are unwrapped unless `KeepSingleton` is set.

---

## 6. Wildcard Behaviors

Source: `internal/evaluator/eval_helpers.go:310-352`

### 6.1 Wildcard on Object

```
Input: {"a": 1, "b": 2, "c": 3}
Expression: *
Result: [1, 2, 3]  (values in insertion order)
```

Array values from fields are flattened:
```
Input: {"a": [1, 2], "b": 3}
Expression: *
Result: [1, 2, 3]
```

### 6.2 Wildcard on Array

Wildcards on arrays recurse into map elements; non-map items are appended as-is if non-nil:
```
Input: [{"a": 1}, {"b": 2}, 3]
Expression: *
Result: [1, 2, 3]
```

```
Input: [{"a": 1}, 3]
Expression: *
Result: [1, 3]
```

### 6.3 Empty Object/Array

```
Input: {}
Expression: *
Result: undefined (nil)
```

---

## 7. Sequence Collapse Rules

Source: `internal/evaluator/value.go:54-92`

### 7.1 CollapseSequence

| Sequence Length | KeepSingleton | Result |
|---|---|---|
| 0 | false | `nil` (undefined) |
| 0 | true | `nil` (undefined) |
| 1 | false | element (unwrapped) |
| 1 | true | `[element]` (kept as array) |
| 2+ | false | `[]any{...}` (cloned slice) |
| 2+ | true | `[]any{...}` (cloned slice) |

### 7.2 CollapseAndKeep (for `[]` suffix)

When `keepArray` is true:
- Sequence -> CollapseSequence with KeepSingleton forced true
- `[]any` -> returned as-is
- `nil` -> returned as-is (not wrapped)
- scalar -> wrapped in `[]any{scalar}`

### 7.3 appendToSequence

Source: `eval_helpers.go:13-25`

- `nil` -> skipped (not added)
- `*Sequence` -> recursively append each inner value
- anything else -> appended directly

---

## 8. Sort Behavior

Source: `internal/evaluator/eval_sort.go`, `eval_helpers.go:158-192`

### 8.1 compareOrder Rules

| a | b | Order |
|---|---|---|
| `nil` | `nil` | equal (0) |
| `nil` | non-nil | `nil` sorts AFTER (1) |
| non-nil | `nil` | non-nil sorts BEFORE (-1) |
| number | number | numeric comparison |
| string | string | lexicographic comparison |
| number | string | Error T2007 |
| other | other | Error T2008 |

`nil` here is an **undefined sort key** — the term produced nothing for that
item — not the JSON value `null`. That is what CLAUDE.md's INV-SORT-STABLE
means by "nils sort after non-nils": `[{"b":2},{"c":9},{"b":1}]^(b)` is
`[{"b":1},{"b":2},{"c":9}]`, key-less last. A `null` *value* is not orderable
at all, so `[null,1]^($)` is a T2008.

The codes differ by entry point: the `^(…)` stage raises T2007/T2008 as above,
while `$sort` without a comparator raises **D3070** for any pair it cannot
order — `$sort([1,null])`, `$sort([true,false])`, `$sort([{"a":2},{"a":1}])`
and `$sort([1,"x"])` alike. That last one is the case the remap used to miss:
until jsntrs-bez's correction the arm remapped only T2008, so a string/number
mix leaked T2007 and the one condition D3070 names had two codes. D3070's own
text is the rule — "The single argument form of the sort function can only be
applied to an array of strings or an array of numbers. Use the second argument
to specify a comparison function" — and a mixed array is neither.

### 8.2 Sort Stability

Go's `slices.SortStableFunc` is used -> stable sort. Equal elements preserve original order.

### 8.3 Multi-Key Sort

Sort terms are evaluated left to right. First non-zero comparison wins. Descending terms negate the comparison result.

### 8.4 What a sort step contributes to the enclosing sequence

Waves 5-7 pinned these; they were never written down, and the next reader
should not have to re-derive them from the reference (jsntrs-bez). The rule
they all follow is **R8** of `docs/sequence-and-keep-array.md`, which outranks
`docs/spec.md`:

> **Sort** | seq`^(`expr`)` | Sorts (re-orders) the input sequence according
> to the criteria in parentheses.
> — <https://docs.jsonata.org/processing> § JSONata path processing

A re-ordering is a *permutation*. It changes neither the membership of the
sequence, nor how many values it holds, nor any flag on it. Everything below
is that one sentence applied.

**1. The output collapses exactly as the input would have.** A sort stage is a
sub-expression, and § Sequences rule 2 gives a sub-expression's single value
back "without any surrounding structure". So a one-member operand yields that
member, uncollapsed sequences are never handed on, and a following `[]` still
has something to flag:

| expression | document | result |
|---|---|---|
| `a^(b)` | `{"a":[{"b":1}]}` | `{"b":1}` |
| `a^(b)` | `{"a":{"b":1}}` | `{"b":1}` |
| `x.a^(b)` | `{"x":{"a":[{"b":1}]}}` | `{"b":1}` |
| `$count(a^($))` | `{"a":[[3,1,2]]}` | `3` — one member, itself a 3-element array |
| `a.b^($).$sum($)` | `{"a":{"b":[[7,8]]}}` | `[7,8]` — the map stage after it sees one value |

Returning a wrapped one-item sequence instead was jsntrs-by0; `sort_evaluated_items`
in `evaluator/mod.rs` carries the derivation.

**2. Empty operands.** A missing operand leaves an empty sequence to sort, so
`x^(y)` yields undefined where `x` is missing. On `{"a":[]}`, `a^($)` yields
undefined because the sort processes the array's zero elements (jsntrs-jys).
Plain `a` yields `[]`. See [the resolved Q2](sequence-and-keep-array.md#q2-a-sort-over-an-empty-matched-array).

**3. The keep-array marker rides across the sort unchanged**, and it does not
matter which side of the `^(…)` it was written on — S10 puts `[]` "on any step
in the path expression", so `X[]^(k)` and `X^(k)[]` are the same expression as
far as the flag is concerned. Both keep the wrap:

| expression | document | result |
|---|---|---|
| `a[]^(b)` | `{"a":{"b":1}}` | `[{"b":1}]` |
| `a^(b)[]` | `{"a":{"b":1}}` | `[{"b":1}]` |
| `a[]^(b)[0]` | `{"a":[{"b":1},{"b":2}]}` | `[{"b":1}]` |
| `a[]^(b).b` | `{"a":[{"b":1}]}` | `[1]` |

Three places make that work, and all three are load-bearing:

- **Parse (`parser/process::wrap_decorated_step`, jsntrs-p0v.20).** A `Sort`
  carrying `keep_array` is wrapped in a single-step `Path` holding
  `keep_singleton_array`, because the sort evaluator cannot mark a singleton
  on its own. `Wildcard` gets the same treatment; `Descendant` deliberately
  does not.
- **Read the operand's flag from two places (`eval_sort`, jsntrs-by0).** For
  `a[]^(b)` the flag arrives either as `keep_singleton` on the evaluated
  `Sequence`, or — when the step matched an array straight out of the input —
  only on the operand's `Path` node, because marking a matched array is not
  allowed. Reading just one of the two loses the flag for one of the shapes.
- **Re-apply it to the sorted result.** The permutation does not consume the
  flag, so `eval_sort` marks the output again.

**4. Parent tracking preserves the same result shape.** A sort that uses
`%` in a key runs through `eval_sort_with_parent_tracking`.
`a[]^(%.k)` on `{"a":{"b":1},"k":2}` yields `[{"b":1}]` (jsntrs-09h).
Both sort paths yield undefined for a matched empty array (jsntrs-jys).

**5. Inside a tuple path, a sort step may empty the context set.** The path
loop's "no contexts left → undefined" early return is skipped for a sort step
(`evaluator/path.rs`): a sort applies to all tuple contexts at once rather than
per context, so it is evaluated by `eval_tuple_sort_step` and the loop
continues.

**6. `$sort` the function is not a sort stage.** It returns its input
unchanged whenever that holds fewer than two elements — before any comparator
runs — so `$sort([{"a":1}])` is `[{"a":1}]` while `$sort([{"a":2},{"a":1}])`
is a D3070, and a broken comparator is never noticed on a one-element input.
It also always answers an *array*: `$sort([5])` is `[5]` where the stage
`[5]^($)` is `5`, because a function's return value is not a path stage's
sequence.

---

## 9. Transform Behavior

jsntrs makes a copy of the input with shared containers. It evaluates the
pattern against that copy and rewrites containers with copy-on-write.
It identifies targets by object identity and keeps the original input intact.

Both clauses evaluate against the original matching object. An update object
supplies fields to add or replace. The delete clause accepts a field name or
an array of field names. A clause that yields null or undefined does nothing.
Other update values raise T2011. Other delete values raise T2012.

When the pattern produces a defined result with no object targets, jsntrs
validates the clauses against the document and returns it without edits.
See [the transform operator](https://docs.jsonata.org/other-operators)
and [the implementation notes](spec.md#413-transform-operator-eval_transformgo).

---

## 10. Group-By Behavior

For each item, jsntrs evaluates the key expressions in pair order. It skips
undefined keys. Any other non-string value raises T1003. A key that occurs
in two different pairs raises D1009. After grouping, jsntrs evaluates one
value per key in first-seen order and omits undefined values from the result.

The value sees the single member or the array of group members. Standard
grouping provides `$index` for the first member's position and `$key` for
the group key. Tuple grouping uses the member environments, which carry
their own bindings. See [the grouping guide](https://docs.jsonata.org/sorting-grouping#grouping)
and [the details on empty bases and tuple bindings](spec.md#412-group-by-eval_groupgo).

---

## 11. Lambda/Closure Behavior

### 11.1 Closure Capture

Lambdas capture their enclosing environment at definition time. Variables from outer scopes are accessible.

### 11.2 Zero-Param Focus Capture

Zero-parameter lambdas capture `$` (focus) at definition time. When called, the body evaluates with the definition-time focus, not the call-site focus.

### 11.3 HOF Callback Arity

Source: `functions/hof_funcs.go`

| Lambda Params | Args Passed |
|---|---|
| 0 | `[]` (empty) |
| 1 | `[value]` |
| 2 | `[value, index]` |
| 3+ | `[value, index, array]` |

This table applies to array callbacks such as `$map` and `$filter`. For
`$each` and `$sift`, the second parameter is the key and the third is
the object. These calls pass only the value to a builtin callback.
`$reduce` passes the accumulator and value, and supplies the index and
array when the lambda declares those parameters.

### 11.4 Tail-Call Optimization

- Lambdas in tail position are marked as thunks at parse time
- `callFunction` implements a trampoline loop
- Max iterations = call depth limit * 10000
- Prevents stack overflow for recursive functions

---

## 12. Context Variables

| Variable | Meaning |
|---|---|
| `$` | Current focus (input to current expression) |
| `$$` | Root input (bound at top level) |
| `%` | Parent value in path context (navigates environment chain) |
| `$index` | First member's index in a standard group-by value |
| `$key` | Key in a standard group-by value |
