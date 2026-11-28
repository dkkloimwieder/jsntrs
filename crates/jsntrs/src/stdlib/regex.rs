//! Regex literals, matcher continuations, and regex-aware builtins.
//!
//! Port of Go `functions/string_match_replace.go` and `internal/evaluator/eval_regex.go`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use compact_str::CompactString;
use foldhash::fast::RandomState;

// Backend selection: `regex` wins when both features are enabled.
#[cfg(feature = "regex")]
use regex::{Captures, Match, Regex};

#[cfg(all(feature = "regex-lite", not(feature = "regex")))]
use regex_lite::{Captures, Match, Regex};

// Both crates escape the same metacharacters. Use the lightweight helper
// whenever it is enabled, including when the full engine compiles the pattern.
#[cfg(all(feature = "regex", not(feature = "regex-lite")))]
use regex::escape as regex_escape;
#[cfg(feature = "regex-lite")]
use regex_lite::escape as regex_escape;

#[cfg(not(any(feature = "regex", feature = "regex-lite")))]
compile_error!(
    "jsntrs requires a regex backend: enable feature \"regex\" (default) or \"regex-lite\""
);

use crate::error::{JsonataError, JsonataResult};
use crate::evaluator::{Environment, FunctionValue, call_function, collapse_sequence};
use crate::parser::AstArena;
use crate::value::{ObjectMap, Value};

/// Compiled regexes cached per thread, keyed by `"<flags>\0<pattern>"`
/// (flags first — they're short and `'\0'` can never appear in them).
/// Go caches compiled regexes in a `sync.Map`; `Value` is `!Send`, so a
/// thread_local suffices here. Bounded: cleared wholesale when full so
/// dynamically generated patterns can't grow it without bound.
const REGEX_CACHE_CAP: usize = 256;

/// Flags component marking an escaped string-literal pattern
/// (`$match(s, "a.b")` matches the literal text). Never a real flag
/// character, so these entries can't collide with `<pattern>` + flags.
const LITERAL_MARKER: char = '\u{1}';

thread_local! {
    static REGEX_CACHE: RefCell<HashMap<CompactString, Rc<Regex>, RandomState>> =
        RefCell::new(HashMap::default());
    static LITERAL_CACHE: RefCell<HashMap<CompactString, Rc<RegexMatcher>, RandomState>> =
        RefCell::new(HashMap::default());
}

/// A callable regex literal. Builtins can use its compiled pattern directly
/// when they do not need to materialize a matcher protocol object.
#[derive(Debug)]
pub struct RegexMatcher {
    regex: Result<Rc<Regex>, JsonataError>,
}

impl RegexMatcher {
    pub(crate) fn call(&self, args: &[Value]) -> JsonataResult {
        let Some(Value::String(subject)) = args.first() else {
            return Ok(Value::Undefined);
        };
        let regex = self
            .compiled()
            .map_err(|err| JsonataError::new("D1002", format!("invalid regex: {}", err.message)))?;
        regex_match_object(regex, &Rc::from(subject.as_str()), None)
    }

    fn compiled(&self) -> JsonataResult<&Rc<Regex>> {
        self.regex.as_ref().map_err(Clone::clone)
    }
}

pub(crate) fn regex_literal(pattern: &str, flags: &str) -> Value {
    Value::Function(Box::new(FunctionValue::Regex(cached_matcher(
        pattern, flags,
    ))))
}

fn cached_matcher(pattern: &str, flags: &str) -> Rc<RegexMatcher> {
    let key = cache_key(flags, pattern);
    LITERAL_CACHE.with(|cache| {
        if let Some(matcher) = cache.borrow().get(key.as_str()) {
            return Rc::clone(matcher);
        }
        let matcher = Rc::new(RegexMatcher {
            regex: cached_or_compile(key.clone(), || compile_regex_uncached(pattern, flags)),
        });
        let mut cache = cache.borrow_mut();
        if cache.len() >= REGEX_CACHE_CAP {
            cache.clear();
        }
        cache.insert(key, Rc::clone(&matcher));
        matcher
    })
}

pub(crate) fn call_pattern_object(piped: &Value, pattern_object: &ObjectMap) -> JsonataResult {
    let Some(pattern) = pattern_object.get("pattern").and_then(Value::as_str) else {
        return Ok(Value::Undefined);
    };
    let flags = pattern_object
        .get("flags")
        .and_then(Value::as_str)
        .unwrap_or("");
    cached_matcher(pattern, flags).call(std::slice::from_ref(piped))
}

fn cache_key(flags_component: &str, pattern: &str) -> CompactString {
    let mut key = CompactString::with_capacity(flags_component.len() + 1 + pattern.len());
    key.push_str(flags_component);
    key.push('\0');
    key.push_str(pattern);
    key
}

/// Return the cached regex for `key`, compiling (and caching) on miss.
fn cached_or_compile(
    key: compact_str::CompactString,
    compile: impl FnOnce() -> Result<Regex, JsonataError>,
) -> Result<Rc<Regex>, JsonataError> {
    REGEX_CACHE.with(|cache| {
        if let Some(re) = cache.borrow().get(key.as_str()) {
            return Ok(Rc::clone(re));
        }
        let re = Rc::new(compile()?);
        let mut map = cache.borrow_mut();
        if map.len() >= REGEX_CACHE_CAP {
            map.clear();
        }
        map.insert(key, Rc::clone(&re));
        Ok(re)
    })
}

/// Compile a regex from a pattern string and flags, with per-thread caching.
///
/// # Errors
/// Returns `D3137` if the pattern is not a valid regular expression.
pub fn compile_regex(pattern: &str, flags: &str) -> Result<Rc<Regex>, JsonataError> {
    cached_or_compile(cache_key(flags, pattern), || {
        compile_regex_uncached(pattern, flags)
    })
}

fn compile_regex_uncached(pattern: &str, flags: &str) -> Result<Regex, JsonataError> {
    let mut inline = String::new();
    if flags.contains('i') {
        inline.push('i');
    }
    if flags.contains('m') {
        inline.push('m');
    }
    if flags.contains('s') {
        inline.push('s');
    }
    let full = if inline.is_empty() {
        pattern.to_string()
    } else {
        format!("(?{inline}){pattern}")
    };
    Regex::new(&full).map_err(|e| JsonataError::new("D3137", format!("invalid regex: {e}")))
}

/// Resolve a literal regex, a string pattern, or a legacy pattern object.
fn compile_regex_arg(v: &Value) -> Result<Rc<Regex>, JsonataError> {
    match v {
        Value::String(s) => {
            let mut key = compact_str::CompactString::with_capacity(s.len() + 2);
            key.push(LITERAL_MARKER);
            key.push('\0');
            key.push_str(s);
            cached_or_compile(key, || {
                let escaped = regex_escape(s);
                Regex::new(&escaped)
                    .map_err(|e| JsonataError::new("D3137", format!("regex error: {e}")))
            })
        }
        Value::Object(obj) => {
            let pattern: &str = match obj.get("pattern") {
                Some(Value::String(s)) => s,
                _ => "",
            };
            let flags: &str = match obj.get("flags") {
                Some(Value::String(s)) => s,
                _ => "",
            };
            compile_regex(pattern, flags)
        }
        Value::Function(func) => match func.unrooted() {
            FunctionValue::Regex(matcher) => matcher.compiled().map(Rc::clone),
            _ => Err(pattern_type_error()),
        },
        _ => Err(pattern_type_error()),
    }
}

fn pattern_type_error() -> JsonataError {
    JsonataError::new("T0410", "expected a string or regex pattern")
}

/// Running (byte offset, char count) cursor over a subject string. Matches
/// arrive in ascending order, so each char-index computation advances from
/// the previous position instead of recounting from the start of the string
/// — which made many-match `$match`/`$replace` quadratic.
#[derive(Clone, Copy)]
struct CharCursor {
    byte: usize,
    chars: usize,
}

impl CharCursor {
    fn new() -> Self {
        Self { byte: 0, chars: 0 }
    }

    /// Char index of `byte_pos`, which must not precede the previous call's.
    fn char_index(&mut self, s: &str, byte_pos: usize) -> usize {
        self.chars += s[self.byte..byte_pos].chars().count();
        self.byte = byte_pos;
        self.chars
    }

    /// Translate a nondecreasing code-point offset back to a byte boundary.
    fn byte_index(&mut self, s: &str, char_pos: usize) -> Option<usize> {
        let advance = char_pos.checked_sub(self.chars)?;
        if advance > 0 {
            let (offset, ch) = s[self.byte..].char_indices().nth(advance - 1)?;
            self.byte += offset + ch.len_utf8();
            self.chars = char_pos;
        }
        Some(self.byte)
    }
}

fn regex_match_object(
    regex: &Rc<Regex>,
    subject: &Rc<str>,
    previous_end: Option<CharCursor>,
) -> JsonataResult {
    let mut cursor = previous_end.unwrap_or_else(CharCursor::new);
    let Some(mut caps) = regex.captures_at(subject, cursor.byte) else {
        return Ok(Value::Undefined);
    };
    let mut m = whole_match(&caps)?;
    // The backend's captures iterator skips empty matches ending at the
    // preceding match's end. Mirror its progress at a UTF-8 boundary.
    if previous_end.is_some() && m.end() == cursor.byte {
        let Some(ch) = subject[cursor.byte..].chars().next() else {
            return Ok(Value::Undefined);
        };
        let Some(after_empty) = regex.captures_at(subject, cursor.byte + ch.len_utf8()) else {
            return Ok(Value::Undefined);
        };
        caps = after_empty;
        m = whole_match(&caps)?;
    }
    let start = cursor.char_index(subject, m.start());
    let end = cursor.char_index(subject, m.end());
    let regex = Rc::clone(regex);
    let subject = Rc::clone(subject);
    let next: Rc<crate::evaluator::BuiltinFn> =
        Rc::new(move |_, _| regex_match_object(&regex, &subject, Some(cursor)));

    let mut obj = ObjectMap::default();
    obj.insert("match".into(), Value::String(m.as_str().into()));
    obj.insert("start".into(), Value::Number(start as f64));
    obj.insert("end".into(), Value::Number(end as f64));
    obj.insert("groups".into(), Value::Array(capture_groups(&caps)));
    obj.insert(
        "next".into(),
        Value::Function(Box::new(FunctionValue::Builtin(next))),
    );
    Ok(Value::Object(Rc::new(obj)))
}

fn whole_match<'s>(captures: &Captures<'s>) -> JsonataResult<Match<'s>> {
    captures
        .get(0)
        .ok_or_else(|| JsonataError::new("D0000", "regex captures must contain the full match"))
}

fn capture_groups(caps: &Captures<'_>) -> Rc<[Value]> {
    (1..caps.len())
        .map(|i| Value::String(caps.get(i).map_or("", |group| group.as_str()).into()))
        .collect()
}

/// The published `$match` element and replacement callback argument use
/// a code-point index and carry only match text and capture groups.
fn published_match(text: &str, index: usize, groups: Rc<[Value]>) -> Value {
    let mut obj = ObjectMap::default();
    obj.insert("match".into(), Value::String(text.into()));
    obj.insert("index".into(), Value::Number(index as f64));
    obj.insert("groups".into(), Value::Array(groups));
    Value::Object(Rc::new(obj))
}

fn build_match_object(
    s: &str,
    caps: &Captures<'_>,
    m: Match<'_>,
    cursor: &mut CharCursor,
) -> Value {
    published_match(
        m.as_str(),
        cursor.char_index(s, m.start()),
        capture_groups(caps),
    )
}

/// `$match(str, pattern, limit?)`
///
/// # Errors
/// Returns `T0410` for type mismatches and `D3137` for invalid regex patterns.
pub fn fn_match(
    args: &[Value],
    _focus: &Value,
    env: &Rc<Environment>,
    arena: &AstArena,
) -> JsonataResult {
    if args.len() < 2 {
        return Err(JsonataError::new(
            "T0410",
            "$match: requires at least 2 arguments",
        ));
    }
    if args[0].is_undefined() {
        return Ok(Value::Undefined);
    }
    let s: &str = match &args[0] {
        Value::String(s) => s,
        _ => {
            return Err(JsonataError::new(
                "T0410",
                "$match: argument 1 must be a string",
            ));
        }
    };

    // Go: absent/undefined or negative -> unlimited; non-number -> T0410;
    // fractional truncates.
    let limit: Option<usize> = match args.get(2) {
        None | Some(Value::Undefined) => None,
        Some(Value::Number(n)) => {
            if *n < 0.0 {
                None
            } else {
                Some(*n as usize)
            }
        }
        Some(_) => {
            return Err(JsonataError::new(
                "T0410",
                "$match: argument 3 must be a number",
            ));
        }
    };

    let mut result = Vec::new();
    if let Some(matcher) = custom_matcher(&args[1]) {
        visit_custom_matches(s, matcher, limit, env, arena, |matched| {
            result.push(published_match(matched.text, matched.index, matched.groups));
            Ok(())
        })?;
        return Ok(match_sequence(result));
    }

    let re = compile_regex_arg(&args[1])?;

    let mut cursor = CharCursor::new();
    for caps in re.captures_iter(s).take(limit.unwrap_or(usize::MAX)) {
        let m = whole_match(&caps)?;
        result.push(build_match_object(s, &caps, m, &mut cursor));
    }

    Ok(match_sequence(result))
}

/// Wrap `$match` results in the internal sequence the reference builds with
/// `createSequence()`: the singleton collapse belongs to the consumer of the
/// call, which is what lets `$match(s, r)[]` keep a single match wrapped
/// (jsntrs-e8l, jsntrs-p0v.6).
fn match_sequence(matches: Vec<Value>) -> Value {
    Value::Sequence(Box::new(crate::value::Sequence::with_items(matches)))
}

fn custom_matcher(pattern: &Value) -> Option<&FunctionValue> {
    match pattern {
        Value::Function(func) if !matches!(func.unrooted(), FunctionValue::Regex(_)) => Some(func),
        _ => None,
    }
}

struct CustomMatch<'s> {
    text: &'s str,
    span: Range<usize>,
    index: usize,
    groups: Rc<[Value]>,
}

fn invalid_match(message: &str) -> JsonataError {
    JsonataError::new("T1010", message)
}

fn match_offset(obj: &ObjectMap, field: &str, byte_len: usize) -> Option<usize> {
    let n = obj.get(field)?.as_f64()?;
    (n >= 0.0 && n <= byte_len as f64 && n.fract() == 0.0).then_some(n as usize)
}

fn parse_custom_match<'s>(
    obj: &ObjectMap,
    subject: &'s str,
    cursor: &mut CharCursor,
) -> JsonataResult<CustomMatch<'s>> {
    let index = match_offset(obj, "start", subject.len())
        .ok_or_else(|| invalid_match("matcher start must be a nonnegative integer offset"))?;
    let end_index = match_offset(obj, "end", subject.len())
        .ok_or_else(|| invalid_match("matcher end must be a nonnegative integer offset"))?;
    let start = cursor
        .byte_index(subject, index)
        .ok_or_else(|| invalid_match("matcher start is out of order or outside the subject"))?;
    let end = cursor
        .byte_index(subject, end_index)
        .ok_or_else(|| invalid_match("matcher end is out of order or outside the subject"))?;
    let text = &subject[start..end];
    if obj.get("match").and_then(Value::as_str) != Some(text) {
        return Err(invalid_match(
            "matcher text must equal the subject at its offsets",
        ));
    }
    let groups = match obj.get("groups") {
        None | Some(Value::Undefined) => Rc::from([]),
        Some(Value::Array(groups)) if groups.iter().all(|group| group.as_str().is_some()) => {
            Rc::clone(groups)
        }
        _ => return Err(invalid_match("matcher groups must be an array of strings")),
    };
    Ok(CustomMatch {
        text,
        span: start..end,
        index,
        groups,
    })
}

/// A matcher receives the subject, then its result's `next` functions
/// advance without arguments. Check the output before consumers slice UTF-8.
fn visit_custom_matches<'s>(
    subject: &'s str,
    matcher: &FunctionValue,
    limit: Option<usize>,
    env: &Rc<Environment>,
    arena: &AstArena,
    mut visit: impl FnMut(CustomMatch<'s>) -> JsonataResult<()>,
) -> JsonataResult<usize> {
    let limit = limit.unwrap_or(usize::MAX);
    if limit == 0 {
        return Ok(0);
    }
    let mut next = call_function(
        matcher,
        &[Value::String(subject.into())],
        &Value::Undefined,
        env,
        arena,
    )?;
    let mut count = 0;
    let mut cursor = CharCursor::new();
    let mut previous_empty = false;

    while count < limit {
        env.poll_cancelled(count)?;
        let obj = match collapse_sequence(next) {
            Value::Undefined => break,
            Value::Object(obj) => obj,
            _ => {
                return Err(invalid_match(
                    "matcher must return a match object or nothing",
                ));
            }
        };
        let previous_end = cursor.byte;
        let found = parse_custom_match(&obj, subject, &mut cursor)?;
        if previous_empty && found.span.end == previous_end {
            return Err(invalid_match(
                "matcher continuation must advance through the subject",
            ));
        }
        previous_empty = found.span.is_empty();
        visit(found)?;
        count += 1;
        if count == limit {
            break;
        }
        let continuation = match obj.get("next") {
            None | Some(Value::Undefined) => break,
            Some(Value::Function(func)) => func,
            _ => return Err(invalid_match("matcher continuation must be a function")),
        };
        next = call_function(continuation, &[], &Value::Undefined, env, arena)?;
    }
    Ok(count)
}

pub(super) fn contains_matcher(
    subject: &str,
    matcher: &FunctionValue,
    env: &Rc<Environment>,
    arena: &AstArena,
) -> JsonataResult<bool> {
    if let FunctionValue::Regex(matcher) = matcher.unrooted() {
        return matcher
            .compiled()
            .map(|regex| regex.is_match(subject))
            .map_err(|e| {
                JsonataError::new("D3010", format!("$contains: invalid regex: {}", e.message))
            });
    }
    visit_custom_matches(subject, matcher, Some(1), env, arena, |_| Ok(())).map(|count| count != 0)
}

pub(super) fn split_matcher(
    subject: &str,
    matcher: &FunctionValue,
    limit: Option<usize>,
    env: &Rc<Environment>,
    arena: &AstArena,
) -> JsonataResult<Vec<Value>> {
    if let FunctionValue::Regex(matcher) = matcher.unrooted() {
        let regex = matcher.compiled().map_err(|e| {
            JsonataError::new("D3010", format!("$split: invalid regex: {}", e.message))
        })?;
        return Ok(regex
            .split(subject)
            .take(limit.unwrap_or(usize::MAX))
            .map(|part| Value::String(part.into()))
            .collect());
    }
    if limit == Some(0) {
        return Ok(Vec::new());
    }
    let mut parts = Vec::new();
    let mut previous_end = 0;
    visit_custom_matches(subject, matcher, limit, env, arena, |matched| {
        parts.push(Value::String(
            subject[previous_end..matched.span.start].into(),
        ));
        previous_end = matched.span.end;
        Ok(())
    })?;
    if limit != Some(parts.len()) {
        parts.push(Value::String(subject[previous_end..].into()));
    }
    Ok(parts)
}

/// `$replace(str, pattern, replacement, limit?)`
///
/// # Errors
/// Returns `T0410` for type mismatches, `D3137` for invalid regex, and `D1004` on match failure.
pub fn fn_replace(
    args: &[Value],
    _focus: &Value,
    env: &Rc<Environment>,
    arena: &AstArena,
) -> JsonataResult {
    if args.is_empty() || args[0].is_undefined() {
        return Ok(Value::Undefined);
    }
    let s: compact_str::CompactString = match &args[0] {
        Value::String(s) => s.clone(),
        _ => {
            return Err(JsonataError::new(
                "T0410",
                "$replace: argument 1 must be a string",
            ));
        }
    };
    if args.len() < 3 {
        return Err(JsonataError::new(
            "T0410",
            "$replace: argument 3 (replacement) is required",
        ));
    }

    // Reference signature `<s-(sf)(sf)n?:s>`: the limit parameter accepts a
    // number, `undefined`, or nothing at all. Every other type — null, string,
    // boolean, array, object, function — fails signature validation with
    // T0410 before the D3011 range check gets a say (jsntrs-p0v.4).
    let limit: Option<usize> = match args.get(3) {
        None | Some(Value::Undefined) => None,
        Some(Value::Number(n)) => {
            if *n < 0.0 {
                return Err(JsonataError::new(
                    "D3011",
                    "$replace: fourth argument must not be negative",
                ));
            }
            Some(*n as usize)
        }
        Some(_) => {
            return Err(JsonataError::new(
                "T0410",
                "$replace: fourth argument must be a number",
            ));
        }
    };

    // String pattern with string replacement — simple case.
    if let (Value::String(pattern), Value::String(replacement)) = (&args[1], &args[2]) {
        if pattern.is_empty() {
            return Err(JsonataError::new(
                "D3010",
                "$replace: pattern cannot be an empty string",
            ));
        }
        return Ok(Value::String(
            replace_n_literal(&s, pattern, replacement, limit).into(),
        ));
    }

    if let Some(matcher) = custom_matcher(&args[1]) {
        return replace_custom_matcher(&s, matcher, &args[2], limit, env, arena)
            .map(|s| Value::String(s.into()));
    }

    // Regex pattern.
    let re = compile_regex_arg(&args[1])?;

    match replacement_arg(&args[2])? {
        Replacement::Text(replacement) => {
            replace_regex_string(&s, &re, replacement, limit).map(|s| Value::String(s.into()))
        }
        Replacement::Callback(func) => {
            replace_with_fn(&s, &re, func, limit, env, arena).map(|s| Value::String(s.into()))
        }
    }
}

enum Replacement<'a> {
    Text(&'a str),
    Callback(&'a FunctionValue),
}

fn replacement_arg(value: &Value) -> JsonataResult<Replacement<'_>> {
    match value {
        Value::String(text) => Ok(Replacement::Text(text)),
        Value::Function(callback) => Ok(Replacement::Callback(callback)),
        _ => Err(JsonataError::new(
            "T0410",
            "$replace: argument 3 must be a string or function",
        )),
    }
}

fn replace_custom_matcher(
    subject: &str,
    matcher: &FunctionValue,
    replacement: &Value,
    limit: Option<usize>,
    env: &Rc<Environment>,
    arena: &AstArena,
) -> JsonataResult<String> {
    let replacement = replacement_arg(replacement)?;
    if limit == Some(0) {
        return Ok(subject.to_owned());
    }
    let mut result = String::new();
    let mut previous_end = 0;
    visit_custom_matches(subject, matcher, limit, env, arena, |matched| {
        if matched.span.is_empty() {
            return Err(empty_replacement_match());
        }
        result.push_str(&subject[previous_end..matched.span.start]);
        match replacement {
            Replacement::Text(template) => {
                let groups: Vec<_> = matched.groups.iter().filter_map(Value::as_str).collect();
                result.push_str(&expand_replacement(template, matched.text, &groups));
            }
            Replacement::Callback(callback) => {
                let value = published_match(matched.text, matched.index, matched.groups);
                result.push_str(&replacement_from_callback(callback, value, env, arena)?);
            }
        }
        previous_end = matched.span.end;
        Ok(())
    })?;
    result.push_str(&subject[previous_end..]);
    Ok(result)
}

fn empty_replacement_match() -> JsonataError {
    JsonataError::new("D1004", "$replace: the regex matched a zero-length string")
}

fn replacement_from_callback(
    func: &FunctionValue,
    matched: Value,
    env: &Rc<Environment>,
    arena: &AstArena,
) -> JsonataResult<CompactString> {
    let value = call_function(func, &[matched], &Value::Undefined, env, arena)?;
    match collapse_sequence(value) {
        Value::String(value) => Ok(value),
        _ => Err(JsonataError::new(
            "D3012",
            "$replace: replacement function must return a string",
        )),
    }
}

fn replace_n_literal(s: &str, old: &str, replacement: &str, limit: Option<usize>) -> String {
    match limit {
        None => s.replace(old, replacement),
        Some(0) => s.to_string(),
        Some(lim) => {
            let mut result = String::new();
            let mut remaining = s;
            let mut count = 0;
            while count < lim {
                if let Some(idx) = remaining.find(old) {
                    result.push_str(&remaining[..idx]);
                    result.push_str(replacement);
                    remaining = &remaining[idx + old.len()..];
                    count += 1;
                } else {
                    break;
                }
            }
            result.push_str(remaining);
            result
        }
    }
}

fn replace_regex_string(
    s: &str,
    re: &Regex,
    repl: &str,
    limit: Option<usize>,
) -> Result<String, JsonataError> {
    let mut result = String::new();
    let mut prev = 0;
    for (count, caps) in re.captures_iter(s).enumerate() {
        if let Some(lim) = limit
            && count >= lim
        {
            break;
        }
        let m = caps
            .get(0)
            .ok_or_else(|| JsonataError::new("D1004", "$replace: failed to get regex match"))?;
        if m.as_str().is_empty() {
            return Err(empty_replacement_match());
        }
        result.push_str(&s[prev..m.start()]);

        // Expand replacement template with back-references.
        let groups: Vec<&str> = (1..caps.len())
            .map(|i| caps.get(i).map_or("", |g| g.as_str()))
            .collect();
        result.push_str(&expand_replacement(repl, m.as_str(), &groups));

        prev = m.end();
    }
    result.push_str(&s[prev..]);
    Ok(result)
}

fn replace_with_fn(
    s: &str,
    re: &Regex,
    func: &FunctionValue,
    limit: Option<usize>,
    env: &Rc<Environment>,
    arena: &AstArena,
) -> Result<String, JsonataError> {
    let mut result = String::new();
    let mut prev = 0;
    let mut cursor = CharCursor::new();

    for (count, caps) in re.captures_iter(s).enumerate() {
        if let Some(lim) = limit
            && count >= lim
        {
            break;
        }
        let m = caps
            .get(0)
            .ok_or_else(|| JsonataError::new("D1004", "$replace: failed to get regex match"))?;
        if m.as_str().is_empty() {
            return Err(empty_replacement_match());
        }
        result.push_str(&s[prev..m.start()]);

        let match_obj = build_match_object(s, &caps, m, &mut cursor);
        result.push_str(&replacement_from_callback(func, match_obj, env, arena)?);

        prev = m.end();
    }
    result.push_str(&s[prev..]);
    Ok(result)
}

/// Expand a JSONata replacement template with back-references ($0, $1, etc.)
fn expand_replacement(repl: &str, full_match: &str, groups: &[&str]) -> String {
    let mut result = String::new();
    let bytes = repl.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] != b'$' {
            // Copy the literal run whole: pushing `bytes[i] as char` would
            // Latin-1-widen each byte of a multi-byte UTF-8 character. A `$`
            // byte is always a char boundary, so the slice is valid.
            let start = i;
            while i < bytes.len() && bytes[i] != b'$' {
                i += 1;
            }
            result.push_str(&repl[start..i]);
            continue;
        }
        i += 1; // skip $
        if i >= bytes.len() {
            result.push('$');
            break;
        }
        if bytes[i] == b'$' {
            result.push('$');
            i += 1;
            continue;
        }
        if !bytes[i].is_ascii_digit() {
            // `$` not followed by a digit stays literal; the next iteration's
            // literal-run copy picks up the following character intact.
            result.push('$');
            continue;
        }
        // Collect digit run.
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let num_str = &repl[start..i];
        let n: usize = num_str.parse().unwrap_or(0);
        if n == 0 {
            result.push_str(full_match);
        } else if n <= groups.len() {
            result.push_str(groups[n - 1]);
        } else {
            // Try shorter prefixes.
            let mut found = false;
            for plen in (1..num_str.len()).rev() {
                let p: usize = num_str[..plen].parse().unwrap_or(0);
                if p == 0 {
                    result.push_str(full_match);
                    result.push_str(&num_str[plen..]);
                    found = true;
                    break;
                }
                if p <= groups.len() {
                    result.push_str(groups[p - 1]);
                    result.push_str(&num_str[plen..]);
                    found = true;
                    break;
                }
            }
            if !found && num_str.len() > 1 {
                result.push_str(&num_str[1..]);
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evaluator::eval;
    use crate::parser::{Parser, process_ast};

    /// Helper: parse, process, and evaluate a full expression.
    fn eval_expr(src: &str) -> Value {
        let (mut arena, root) = Parser::parse(src).expect("parse failed");
        let root = process_ast(&mut arena, root).expect("process failed");
        let mut env = Environment::new();
        crate::stdlib::register_all(&mut env);
        let env = Rc::new(env);
        eval(&std::sync::Arc::new(arena), root, &Value::Undefined, &env).expect("eval failed")
    }

    #[test]
    fn regex_literals_are_callable_and_continuations_keep_subject_offsets() {
        let expression = r#"(
            $matcher := /(😀)?b/i;
            $first := $matcher("éb b😀B");
            $second := $first.next();
            $third := $second.next();
            [
                $type($matcher),
                $first.match, $first.start, $first.end, $first.groups[0],
                $second.match, $second.start, $second.end,
                $third.match, $third.start, $third.end, $third.groups[0],
                $first.next().start, $exists($third.next())
            ]
        )"#;
        let actual = eval_expr(expression);
        let expected = Value::from_json_str(
            r#"["function", "b", 1, 2, "", "b", 3, 4, "😀B", 4, 6, "😀", 3, false]"#,
        )
        .unwrap();
        assert!(actual.deep_equal(&expected), "got {actual:?}");
    }

    #[test]
    fn regex_continuations_advance_through_empty_utf8_matches() {
        let actual = eval_expr(
            r#"(
                $matcher := /b?/;
                $first := $matcher("😀");
                $last := $first.next();
                [$first.start, $last.start, $last.end, $exists($last.next())]
            )"#,
        );
        let expected = Value::from_json_str("[0, 1, 1, false]").unwrap();
        assert!(actual.deep_equal(&expected), "got {actual:?}");
    }

    #[test]
    fn regex_and_custom_matchers_agree_across_builtins() {
        let matchers = [
            "$matcher := /(b)/;",
            r#"$matcher := function($subject)<s> {(
                $at := function($rest, $offset) {(
                    $prefix := $substringBefore($rest, "b");
                    $start := $offset + $length($prefix);
                    $end := $start + 1;
                    $prefix != $rest ? {
                        "match": "b", "start": $start, "end": $end, "groups": ["b"],
                        "next": function() { $at($substringAfter($rest, "b"), $end) }
                    }
                )};
                $at($subject, 0)
            )};"#,
            "$literal := /(b)/; $matcher := function($s) { $literal($s) };",
        ];
        for (call, json) in [
            (r#"$contains("a😀bèb", $matcher)"#, "true"),
            (r#"$contains("a😀è", $matcher)"#, "false"),
            (r#"$split("a😀bèb", $matcher)"#, r#"["a😀", "è", ""]"#),
            (r#"$split("a😀bèb", $matcher, 2)"#, r#"["a😀", "è"]"#),
            (r#"$split("a😀bèb", $matcher, 0)"#, "[]"),
            (r#"$match("a😀bèb", $matcher).index"#, "[2, 4]"),
            (r#"$match("a😀bèb", $matcher, 1).groups[0]"#, r#""b""#),
            (
                r#"$replace("a😀bèb", $matcher, "«$0$1»")"#,
                r#""a😀«bb»è«bb»""#,
            ),
            (r#"$replace("a😀bèb", $matcher, "X", 0)"#, r#""a😀bèb""#),
            (
                r#"$replace("a😀bèb", $matcher, function($m) { $string($m.index) & $m.groups[0] }, 1)"#,
                r#""a😀2bèb""#,
            ),
        ] {
            for definition in matchers {
                let actual = eval_expr(&format!("({definition}{call})"));
                let expected = Value::from_json_str(json).unwrap();
                assert!(
                    actual.deep_equal(&expected),
                    "{definition} {call} returned {actual:?} instead of {expected:?}"
                );
            }
        }
    }

    #[test]
    fn matcher_limits_stop_before_invoking_unused_continuations() {
        let actual = eval_expr(
            r#"(
                $matcher := function($s) {
                    {"match":"b", "start":1, "end":2, "groups":[],
                     "next":function(){ $error("extra continuation") }}
                };
                [
                    $contains("ab", $matcher),
                    $split("ab", $matcher, 1)[0],
                    $match("ab", $matcher, 1).match,
                    $replace("ab", $matcher, "X", 1)
                ]
            )"#,
        );
        let expected = Value::from_json_str(r#"[true, "a", "b", "aX"]"#).unwrap();
        assert!(actual.deep_equal(&expected), "got {actual:?}");
    }

    #[test]
    fn malformed_matcher_offsets_return_errors_before_utf8_slicing() {
        let subject = "😀";
        for (start, end) in [(-1.0, 1.0), (0.5, 1.0), (0.0, 4.0), (1.0, 0.0)] {
            let source = format!(
                r#"$replace("{subject}", function($s) {{
                    {{"match": "{subject}", "start": {start}, "end": {end}, "groups": []}}
                }}, "x")"#
            );
            let error = crate::Expression::compile(&source)
                .unwrap()
                .evaluate("{}")
                .unwrap_err();
            assert_eq!(error.code, "T1010", "{source}");
        }
    }

    #[test]
    fn compile_regex_applies_inline_flags() {
        assert!(compile_regex("abc", "i").unwrap().is_match("xABCy"));
        assert!(!compile_regex("abc", "").unwrap().is_match("xABCy"));
        assert_eq!(compile_regex("(", "").unwrap_err().code, "D3137");
    }

    /// Char positions across multiple matches: the running cursor must
    /// agree with a from-scratch count even over multibyte chars.
    #[test]
    fn match_positions_stay_correct_across_many_matches() {
        let m = eval_expr(r#"$match("aéxaéxaéx", /x/).index"#);
        let expected = eval_expr("[2, 5, 8]");
        assert!(m.deep_equal(&expected), "got {m:?}");
    }

    /// `index` is a code-point offset, so it feeds straight back into
    /// `$substring`, which is code-point-based too. A UTF-16 code-unit
    /// offset (what jsonata 2.2.2 reports, since it hands back the raw
    /// JS `RegExp` index) would say 3 here and break that round trip.
    #[test]
    fn match_index_is_a_code_point_offset() {
        let m = eval_expr(r#"$match("a😀b😀c", /b/).index"#);
        assert!(m.deep_equal(&Value::Number(2.0)), "got {m:?}");
        let round_trip = eval_expr(r#"$substring("a😀b😀c", $match("a😀b😀c", /b/).index, 1)"#);
        assert!(
            round_trip.deep_equal(&Value::String("b".into())),
            "got {round_trip:?}"
        );
    }

    /// `$replace`'s function replacement is handed "the object structure of
    /// a regex match as described in the `$match` function"
    /// (docs.jsonata.org String Functions, `$replace`) — so `index`, not the
    /// matcher protocol's `start`/`end`/`next`.
    #[test]
    fn replace_callback_receives_the_documented_match_object() {
        let r = eval_expr(r#"$replace("héllo", /l/, function($m) { $string($m.index) })"#);
        assert!(r.deep_equal(&Value::String("hé23o".into())), "got {r:?}");
        let r = eval_expr(r#"$replace("abc", /b/, function($m) { $string($m) })"#);
        assert!(
            r.deep_equal(&Value::String(
                r#"a{"match":"b","index":1,"groups":[]}c"#.into()
            )),
            "got {r:?}"
        );
    }

    #[test]
    fn cache_returns_shared_instance() {
        let a = compile_regex("cache_probe_[0-9]+", "i").unwrap();
        let b = compile_regex("cache_probe_[0-9]+", "i").unwrap();
        assert!(Rc::ptr_eq(&a, &b), "second compile should hit the cache");
        // Different flags are a different entry.
        let c = compile_regex("cache_probe_[0-9]+", "").unwrap();
        assert!(!Rc::ptr_eq(&a, &c));
    }

    /// A string argument matches literally; a regex with the same source
    /// text keeps its metacharacters. The two must not share a cache slot.
    #[test]
    fn escaped_literal_does_not_collide_with_pattern() {
        let pattern = compile_regex("a.b", "").unwrap();
        let literal = compile_regex_arg(&Value::String("a.b".into())).unwrap();
        assert!(pattern.is_match("axb"));
        assert!(!literal.is_match("axb"));
        assert!(literal.is_match("a.b"));
    }

    #[cfg(all(feature = "regex", feature = "regex-lite"))]
    #[test]
    fn combined_features_keep_unicode_matching_and_literal_escaping() {
        let unicode = compile_regex(r"\p{Letter}+", "").unwrap();
        assert!(unicode.is_match("é"));

        let text = r"é🌍\.+*?()|[]{}^$#&-~";
        let literal = compile_regex_arg(&Value::String(text.into())).unwrap();
        assert_eq!(literal.find(text).unwrap().as_str(), text);
    }

    #[test]
    fn cache_clears_when_full_without_dropping_correctness() {
        for i in 0..(2 * REGEX_CACHE_CAP + 10) {
            let re = compile_regex(&format!("full_probe_{i}_[a-z]"), "").unwrap();
            assert!(re.is_match(&format!("full_probe_{i}_x")));
        }
    }

    /// Match positions are character indices, not byte offsets, and
    /// capture groups are reported in order.
    #[test]
    fn match_reports_char_indices_and_groups() {
        let m = eval_expr(r#"$match("héllo world", /(l+)o/)"#);
        let expected = eval_expr(r#"{"match": "llo", "index": 2, "groups": ["ll"]}"#);
        assert!(m.deep_equal(&expected), "got {m:?}");
    }

    /// $match limit semantics, Go-verified 2026-08-07: negative means
    /// unlimited, zero means no matches, fractional truncates, and a
    /// non-numeric limit is T0410 (gnata-nuo.7).
    #[test]
    fn match_limit_edge_cases() {
        assert_eq!(
            eval_expr(r#"$count($match("ababab", /ab/, -1))"#),
            Value::Number(3.0)
        );
        assert_eq!(
            eval_expr(r#"$count($match("ababab", /ab/, 0))"#),
            Value::Number(0.0)
        );
        assert_eq!(
            eval_expr(r#"$count($match("ababab", /ab/, 2))"#),
            Value::Number(2.0)
        );
        assert_eq!(
            eval_expr(r#"$count($match("ababab", /ab/, 1.9))"#),
            Value::Number(1.0)
        );
        let (mut arena, root) = Parser::parse(r#"$match("ababab", /ab/, "x")"#).unwrap();
        let root = process_ast(&mut arena, root).unwrap();
        let mut env = Environment::new();
        crate::stdlib::register_all(&mut env);
        let env = Rc::new(env);
        let err = eval(&std::sync::Arc::new(arena), root, &Value::Undefined, &env).unwrap_err();
        assert_eq!(err.code, "T0410");
    }

    #[test]
    fn zero_match_limit_applies_to_regex_and_custom_matchers() {
        let regex_count = eval_expr(r#"$count($match("ab", /ab/, 0))"#);
        let custom_count = eval_expr(
            r#"$count($match("ab", function($s) { {"match": "ab", "start": 0, "end": 2, "groups": []} }, 0))"#,
        );
        assert_eq!(custom_count, regex_count);
        assert_eq!(custom_count, Value::Number(0.0));
        assert_eq!(
            eval_expr(r#"$count($match("ab", function($s) { $error("unused matcher") }, 0))"#),
            Value::Number(0.0)
        );
    }

    /// $replace supports $N group references (JSONata documentation
    /// example).
    #[test]
    fn replace_supports_group_references() {
        let r = eval_expr(r#"$replace("John Smith", /(\w+)\s(\w+)/, "$2 $1")"#);
        assert!(
            r.deep_equal(&Value::String("Smith John".into())),
            "got {r:?}"
        );
    }

    /// Non-ASCII replacement text must survive template expansion intact
    /// (the byte-wise expansion used to Latin-1-widen multi-byte UTF-8).
    #[test]
    fn replace_preserves_non_ascii_replacement() {
        let r = eval_expr(r#"$replace("hello", /l/, "ü")"#);
        assert!(r.deep_equal(&Value::String("heüüo".into())), "got {r:?}");
        // `$` followed by a non-ASCII char: `$` stays literal, char intact.
        let r = eval_expr(r#"$replace("ab", /b/, "$€")"#);
        assert!(r.deep_equal(&Value::String("a$€".into())), "got {r:?}");
        // Group references mixed with non-ASCII literals.
        let r = eval_expr(r#"$replace("John Smith", /(\w+)\s(\w+)/, "«$2» — «$1»")"#);
        assert!(
            r.deep_equal(&Value::String("«Smith» — «John»".into())),
            "got {r:?}"
        );
    }

    #[test]
    fn split_by_regex() {
        let r = eval_expr(r#"$split("a1b22c", /\d+/)"#);
        let expected = eval_expr(r#"["a", "b", "c"]"#);
        assert!(r.deep_equal(&expected), "got {r:?}");
    }

    #[test]
    fn contains_accepts_regex_patterns() {
        assert!(eval_expr(r#"$contains("abracadabra", /a.*a/)"#).deep_equal(&Value::Bool(true)));
        assert!(eval_expr(r#"$contains("abc", /\d/)"#).deep_equal(&Value::Bool(false)));
    }
}
