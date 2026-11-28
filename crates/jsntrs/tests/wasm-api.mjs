import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import {
  initSync, jsntrsCompile, jsntrsEval, jsntrsEvalHandle,
  jsntrsFormat, jsntrsHighlight, jsntrsReleaseHandle,
} from '../../../pkg/jsntrs.js';
import { editorSpans } from '../../../playground-highlight.mjs';

initSync({ module: readFileSync(new URL('../../../pkg/jsntrs_bg.wasm', import.meta.url)) });

test('each evaluation captures one timestamp before its expression runs', () => {
  const original = Date.now;
  let millis = 1_790_000_000_000;
  Date.now = () => ++millis;
  try {
    const expr = "[$millis(), $toMillis($now()), $eval('$millis()')]";
    for (const expected of [1_790_000_000_001, 1_790_000_000_002]) {
      assert.deepEqual(JSON.parse(jsntrsEval(expr, '{}')), [expected, expected, expected]);
    }
  } finally {
    Date.now = original;
  }
});

test('cached expressions evaluate against each new document', () => {
  const expr = "($f := function($x){$x * 2}; $eval('$f(n)'))";
  assert.equal(jsntrsEval(expr, '{"n":21}'), '42');
  assert.throws(() => jsntrsEval(expr, '{'), { name: 'Error', message: /^D0000:/ });
  assert.equal(jsntrsEval(expr, '{"n":3}'), '6');
  assert.equal(jsntrsEval('missing', '{}'), '');
  assert.equal(jsntrsEval('null', '{}'), 'null');
  assert.throws(() => jsntrsEval('n * 2', '{"n":"text"}'), { name: 'Error', message: /^T2001:/ });
});

test('JSON number output matches ECMAScript Number.toString()', () => {
  for (const n of [
    -0, 1e-7, 1e-6, 1e20, 1e21, 2 ** 53 - 1, 2 ** 53,
    Number.MIN_VALUE, Number.MAX_VALUE, 2.2250738585072014e-308,
    Math.PI, 0.1 + 0.2, -1.2345678901234567,
  ]) {
    const expected = n.toString();
    const input = Object.is(n, -0) ? '-0.0' : expected;
    for (const expr of ['n', 'n * 1']) {
      assert.equal(jsntrsEval(expr, `{"n":${input}}`), expected, `${expr} on ${input}`);
    }
  }
});

test('the WebAssembly engine preserves captures, matcher offsets, and group order', () => {
  const closure = "($make := function($x){function($y){$x + $y}}; $add := $make(n); $eval('$add(2)'))";
  assert.equal(jsntrsEval(closure, '{"n":40}'), '42');

  const matcher = "($re := /x/; $m := $re('😀xαx'); [$m.start, $m.next().start])";
  assert.equal(jsntrsEval(matcher, 'null'), '[1,3]');

  const groups = '$keys(rows{a: n, b: n})';
  const data = '{"rows":[{"a":"2","b":"z","n":1},{"a":"1","b":"y","n":2}]}';
  assert.equal(jsntrsEval(groups, data), '["2","z","1","y"]');
});

test('compiled handles have independent lifetimes', () => {
  const first = jsntrsCompile('$sum(a)');
  const second = jsntrsCompile('$count(a)');
  try {
    assert.notEqual(first, second);
    assert.equal(jsntrsEvalHandle(first, '{"a":[1,2]}'), '3');
    jsntrsReleaseHandle(first);
    assert.throws(() => jsntrsEvalHandle(first, '{}'), { name: 'Error', message: /^unknown handle/ });
    assert.throws(() => jsntrsEvalHandle(second, '{'), { name: 'Error', message: /^D0000:/ });
    assert.equal(jsntrsEvalHandle(second, '{"a":[4,5]}'), '2');
  } finally {
    jsntrsReleaseHandle(first);
    jsntrsReleaseHandle(second);
  }
  assert.throws(() => jsntrsCompile('('), { name: 'Error', message: /^S0203:/ });
});

test('formatting retains comments and surfaces syntax errors', () => {
  const formatted = jsntrsFormat("a'b /* café */");
  assert.match(formatted, /\/\* café \*\//);
  assert.equal(jsntrsEval(formatted, '{"a\'b":7}'), '7');
  assert.equal(jsntrsFormat(formatted), formatted);
  assert.throws(() => jsntrsFormat('('), { name: 'Error', message: /^S0203:/ });
  assert.throws(() => jsntrsHighlight('('), { name: 'Error', message: /^S0203:/ });
});

test('formatting nested templates preserves literal escapes and interpolation comments', () => {
  const source = String.raw`«é \{value\} {<<𐐀 {1+2 /* café */}>>}»`;
  const formatted = jsntrsFormat(source);
  assert.equal(formatted, '«é \\{value\\} {<<𐐀 {1 + 2\n/* café */\n}>>}»');
  assert.equal(jsntrsEval(formatted, 'null'), '"é {value} 𐐀 3"');
  assert.equal(jsntrsFormat(formatted), formatted);
});

test('deep grouped paths report the expression depth limit', () => {
  const groups = count => 'a' + '{"k": $}.k'.repeat(count);
  const count = 256;
  const source = groups(count);
  assert.equal(jsntrsFormat(source), source);
  assert.equal(jsntrsEval(source, '{"a":1}'), '1');
  assert.equal(JSON.parse(jsntrsHighlight(source)).length, 1 + 3 * count);

  const tooDeep = groups(900);
  for (const run of [jsntrsFormat, jsntrsHighlight, expr => jsntrsEval(expr, '{"a":1}')]) {
    assert.throws(() => run(tooDeep), { name: 'Error', message: /^S0210:/ });
  }
});

test('the playground maps UTF-8 token offsets to editor offsets', () => {
  for (const [source, tokens] of [
    ['foo + bar', [['foo', 'name'], ['+', 'operator'], ['bar', 'name']]],
    ["é + 𐐀 + a'b /* € */", [
      ['é', 'name'], ['+', 'operator'], ['𐐀', 'name'], ['+', 'operator'],
      ["a'b", 'name'], ['/* € */', 'comment'],
    ]],
    ['«é {<<𐐀 {$sum(4)+2 /* € */}>>}»', [
      ['«', 'string'], ['é ', 'string'], ['{', 'bracket'],
      ['<<', 'string'], ['𐐀 ', 'string'], ['{', 'bracket'],
      ['$sum', 'function'], ['4', 'number'], ['+', 'operator'], ['2', 'number'],
      ['/* € */', 'comment'], ['}', 'bracket'], ['>>', 'string'],
      ['}', 'bracket'], ['»', 'string'],
    ]],
  ]) {
    const bytes = Buffer.from(source);
    const raw = JSON.parse(jsntrsHighlight(source));
    const editor = editorSpans(source);
    assert.deepEqual(raw.map(([s, e, type]) => [bytes.subarray(s, e).toString(), type]), tokens);
    assert.deepEqual(editor.map(([s, e, type]) => [source.slice(s, e), type]), tokens);
  }
});
