# W3C QT3 `fn:format-number` expectations

Executable evidence for XPath 3.1 F&O §4.7.3–§4.7.5. The QT3 suite is the W3C
XQuery/XPath working groups' own test suite for the F&O specification, so for
`$formatNumber` it **outranks jsonata-js**: where jsonata-js and QT3 disagree,
QT3 is telling you what the picture-string rules mean and jsonata-js is telling
you what one implementation happens to print.

Nothing here is read by `cargo test`. `tests/conformance.rs` walks
`testdata/groups/` only. These files are why a conformance case says what it
says, not a gate of their own — see `../README.md`.

## Provenance

| | |
|---|---|
| Upstream file at fetch | <https://raw.githubusercontent.com/w3c/qt3tests/201a6e466940cdfc727f4babfedcde5332b9f578/fn/format-number.xml> |
| Repository | <https://github.com/w3c/qt3tests> |
| Fetched | 2026-08-15 |
| Repository HEAD at fetch | `201a6e466940cdfc727f4babfedcde5332b9f578` (2026-05-14) |
| Last commit touching the file | `fa2788dc0db2569ccb7e4fdbb4ca8369d00c7320` (2021-09-30) |
| SHA-256 of the fetched XML | `1875ca56ebcb01da7f0f494ce5e5e0f9cc112126efd49afa88aea13071a10287` |
| Bytes | 132,529 |
| Test cases in the file | 269 |

Licence and the notice it requires: **[`LICENSE.md`](LICENSE.md)** — read it
before adding anything here or citing these files anywhere. jsntrs redistributes
this subset under the W3C 3-clause BSD test-suite licence and therefore makes
**no claim of conformance to any W3C specification**.

Run these commands from `testdata/oracles/qt3/` to regenerate both files.

```sh
qt3_dir=$(mktemp -d)
curl --fail --silent --show-error --location --output "$qt3_dir/format-number.xml" \
  https://raw.githubusercontent.com/w3c/qt3tests/201a6e466940cdfc727f4babfedcde5332b9f578/fn/format-number.xml
printf '%s  %s\n' 1875ca56ebcb01da7f0f494ce5e5e0f9cc112126efd49afa88aea13071a10287 \
  "$qt3_dir/format-number.xml" | sha256sum --check &&
  python3 extract-format-number.py "$qt3_dir/format-number.xml" "$qt3_dir/format-number.json" \
    "$qt3_dir/format-number-excluded.jsonl" &&
  mv -f "$qt3_dir/format-number.jsonl" "$qt3_dir/format-number-excluded.jsonl" .
```

## `format-number.jsonl` — 253 single-call cases

One JSON object per line, natural-sorted by case id. Fields:

| Field | Meaning |
|---|---|
| `qt3` | upstream `test-case/@name`; cite this id in a conformance case |
| `value` | the first argument **verbatim** as XQuery source, not converted |
| `picture` | the second argument, string-literal escapes already resolved |
| `decimal_format_name` | the third argument, when the case passes one |
| `decimal_format` | the decimal-format properties in force, merged from the case's `<environment><decimal-format>` and from any `declare [default] decimal-format` prolog |
| `decimal_format_undeclared` | the named format is not declared in this case (these are namespace-resolution tests) |
| `expect` | `{"string": …}`, `{"error": code}`, or `{"any_of": [ … ]}` |
| `dependency` | upstream `<dependency>` elements (spec version, optional features) |
| `query` | the whole upstream query, whitespace-collapsed |

A "single call" is a query that reduces to exactly one `format-number(…)` after
the `declare … decimal-format` prolog is lifted out, `let $x := … return $x` is
unwrapped and the `fn:` prefix is dropped. Of the 16 excluded cases, 11
have a different query shape, four use a computed format name, and one
uses a computed picture. `format-number-excluded.jsonl` records the
reason, the query with whitespace collapsed, and the expectation.
`numberformat320` concatenates the results of three calls with `||`.

## Reading these against JSONata

The mapping is close but not exact, and the differences are where mistakes get
made:

* **The options object is the decimal format.** JSONata's `$formatNumber`
  third argument is an options object with the same property names as XSLT's
  `xsl:decimal-format`; XPath's third argument is instead the *name* of a
  statically declared format. So `decimal_format` here is what a JSONata
  options object can carry. The name fields record the third argument
  and whether it has a matching declaration. An invalid format name
  raises the dynamic error `FODF1280`. XQuery raises static errors for
  invalid declarations, including `XQST0098` for a symbol collision.
  [XPath and XQuery Functions and Operators §4.7.2](https://www.w3.org/TR/xpath-functions-31/#func-format-number),
  [XQuery decimal formats](https://www.w3.org/TR/xquery-31/#id-decimal-format-decl)
* **`value` is XQuery source.** `xs:decimal` can retain more digits than
  a JSONata number stored as a binary double. `numberformat119` and
  `numberformat120` use 18 significant decimal digits that this
  representation cannot preserve. See [the jsntrs numeric model](../../../docs/spec.md#14-number-handling-single-f64-representation).
* **Error codes differ by design.** F&O raises `FODF1310` for a malformed
  picture; JSONata splits the same condition across `D3080`–`D3093`. Compare
  the *classification* (does the picture raise at all?), not the code.
* **`xs:double` vs `xs:decimal` inputs matter.** F&O §4.7.2 says of `$value`:
  "Note that if an `xs:decimal` is supplied, it is not automatically promoted to
  an `xs:double`, as such promotion can involve a loss of precision." Several
  cases exist only to pin that boundary, and JSONata sits permanently on the
  `xs:double` side of it.
