import { jsntrsHighlight } from './pkg/jsntrs.js';

// Rust returns UTF-8 byte offsets. CodeMirror uses UTF-16 code units.
export function editorSpans(doc) {
  const spans = JSON.parse(jsntrsHighlight(doc));
  if (!/[^\x00-\x7f]/u.test(doc)) return spans;

  const offsets = new Map([[0, 0]]);
  let bytes = 0;
  let units = 0;
  for (const char of doc) {
    const code = char.codePointAt(0);
    bytes += code < 0x80 ? 1 : code < 0x800 ? 2 : code < 0x10000 ? 3 : 4;
    units += char.length;
    offsets.set(bytes, units);
  }
  return spans.map(([start, end, type]) => [offsets.get(start), offsets.get(end), type]);
}
