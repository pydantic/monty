//! JSON parsing support for `json.loads()` and `json.load()`.
//!
//! This module owns conversion from JSON bytes into Monty runtime values,
//! including CPython-compatible `JSONDecodeError` construction. `load` reads
//! the file object (see [`FileTarget`]) and parses what it returns.

use std::{borrow::Cow, mem};

use jiter::{Jiter, JiterError, JiterErrorType, JsonErrorType, NumberAny, NumberInt, Peek};

use super::{JsonStringCache, fp::FileTarget};
use crate::{
    args::{ArgValues, FromArgs},
    bytecode::{CallResult, VM},
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    heap::{ContainsHeap, DropGuard, HeapData, HeapId, HeapReadOutput, HeapReader},
    intern::StaticStrings,
    os_dispatch::PostConversionEffect,
    types::{
        Dict, List, LongInt, PyTrait,
        file::apply_buffer_store,
        long_int::{check_decimal_digit_count, decimal_digit_count_ascii},
    },
    value::{VALUE_SIZE, Value},
};

/// Internal error used while building Monty values from streamed JSON.
///
/// JSON syntax failures remain as raw `JiterError` values until
/// `parse_json_bytes()`, while ordinary VM/runtime failures still propagate
/// immediately without being misreported as `JSONDecodeError`.
enum JsonLoadError {
    Parse(JiterError),
    Run(RunError),
}

impl From<JiterError> for JsonLoadError {
    fn from(error: JiterError) -> Self {
        Self::Parse(error)
    }
}

impl From<RunError> for JsonLoadError {
    fn from(error: RunError) -> Self {
        Self::Run(error)
    }
}

/// Result type used internally while streaming JSON from `jiter`.
type ParseResult<T> = Result<T, JsonLoadError>;

/// Maximum JSON nesting depth accepted by `json.loads()`.
///
/// This mirrors the default recursion limit used by `jiter`'s `JsonValue`
/// parser so the lower-level iterator path preserves the same safety boundary.
const JSON_RECURSION_LIMIT: usize = 200;

/// Implements `json.loads(s)` for `str` or `bytes` input.
///
/// `parse_float`, `parse_int`, and `parse_constant` receive the source text of
/// their respective tokens. `cls`, `object_hook`, and `object_pairs_hook` are
/// unsupported.
pub(super) fn call_loads(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let JsonLoadsArgs {
        s,
        parse_float,
        parse_int,
        parse_constant,
    } = JsonLoadsArgs::from_args(args, vm)?;
    let hooks = [parse_float, parse_int, parse_constant];
    defer_drop!(hooks, vm);
    defer_drop_mut!(s, vm);
    let bytes = json_input_bytes(s, vm)?;
    let [parse_float, parse_int, parse_constant] = hooks;
    let hooks = NumberHooks {
        float: parse_float.py_bool(vm)?.then_some(parse_float),
        int: parse_int.py_bool(vm)?.then_some(parse_int),
        constant: parse_constant.py_bool(vm)?.then_some(parse_constant),
    };
    parse_json_bytes(&bytes, &hooks, vm)
}

/// Callbacks that override the default conversion of JSON numbers and constants.
#[derive(Default)]
struct NumberHooks<'a> {
    float: Option<&'a Value>,
    int: Option<&'a Value>,
    constant: Option<&'a Value>,
}

/// Argument shape for `json.loads(s)`.
///
/// CPython's `loads` is a pure-Python `def loads(s, *, cls=None, …)`, so `s`
/// is positional-or-keyword (`json.loads(s='1')` works) and signature errors
/// use `style = def` wording. The additional CPython kwargs (`cls`, `object_hook`,
/// …) are intentionally not implemented; leaving them off this struct means
/// the macro emits the "unexpected keyword" error for them, naming
/// `JSONDecoder.__init__` as CPython does for a keyword the decoder rejects.
#[derive(FromArgs)]
#[from_args(name = "loads", style = def, kwarg_error_name = "JSONDecoder.__init__")]
struct JsonLoadsArgs {
    s: Value,
    #[from_args(kw_only, default = Value::None)]
    parse_float: Value,
    #[from_args(kw_only, default = Value::None)]
    parse_int: Value,
    #[from_args(kw_only, default = Value::None)]
    parse_constant: Value,
}

/// Implements `json.load(fp)`, without the keyword arguments of [`call_loads`].
///
/// An unread `open()` handle suspends for the host's full-file read with
/// [`PostConversionEffect::JsonLoad`] armed, so the parse runs on resume; a
/// loaded one parses the rest of its buffer at once. Any other object has
/// its `read` attribute called synchronously.
pub(super) fn call_load(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let JsonLoadArgs { fp } = JsonLoadArgs::from_args(args, vm)?;
    defer_drop!(fp, vm);
    match FileTarget::reader(fp, vm)? {
        FileTarget::OpenFile(file_id) => {
            let HeapReadOutput::OpenFile(mut file) = vm.heap.read(file_id) else {
                unreachable!("FileTarget::OpenFile points to an OpenFile")
            };
            match file.read_all_with(vm, |file_id| PostConversionEffect::JsonLoad { file_id })? {
                CallResult::Value(text) => parse_owned(text, vm).map(CallResult::Value),
                suspended => Ok(suspended),
            }
        }
        FileTarget::Stream(id) => {
            let text = FileTarget::call_stream(id, StaticStrings::Read, ArgValues::Empty, vm)?;
            parse_owned(text, vm).map(CallResult::Value)
        }
        FileTarget::Method(read) => {
            defer_drop!(read, vm);
            let text = vm.evaluate_function(read, ArgValues::Empty)?;
            parse_owned(text, vm).map(CallResult::Value)
        }
    }
}

/// `JsonLoad` resume: installs the host's content as the file buffer, exactly
/// as `fp.read()` would, then parses it.
pub(crate) fn apply_json_load(file_id: HeapId, result: Value, vm: &mut VM<'_>) -> RunResult<Value> {
    let text = apply_buffer_store(file_id, result, vm)?;
    parse_owned(text, vm)
}

/// Parses what `fp.read()` returned, releasing it afterwards.
fn parse_owned(text: Value, vm: &mut VM<'_>) -> RunResult<Value> {
    defer_drop!(text, vm);
    let bytes = json_input_bytes(text, vm)?;
    parse_json_bytes(&bytes, &NumberHooks::default(), vm)
}

/// Argument shape for `json.load(fp)`, a pure-Python `def` like [`JsonLoadsArgs`]
/// with the same keyword policy.
#[derive(FromArgs)]
#[from_args(name = "load", style = def, kwarg_error_name = "JSONDecoder.__init__")]
struct JsonLoadArgs {
    fp: Value,
}

/// Extracts JSON input bytes, rejecting a leading BOM in `str` input.
fn json_input_bytes<'a, 'h: 'a>(value: &'a Value, vm: &VM<'h>) -> RunResult<Cow<'a, [u8]>> {
    let (bytes, is_str): (Cow<'_, [u8]>, bool) = match value {
        Value::InternString(string_id) => (Cow::Borrowed(vm.interns.get_str(*string_id).as_bytes()), true),
        Value::InlineString(text) => (Cow::Borrowed(text.as_str().as_bytes()), true),
        Value::InternBytes(bytes_id) => (Cow::Borrowed(vm.interns.get_bytes(*bytes_id)), false),
        Value::Ref(heap_id) => match vm.heap.get(*heap_id) {
            HeapData::Str(s) => (Cow::Owned(s.as_str().as_bytes().to_vec()), true),
            HeapData::Bytes(b) => (Cow::Owned(b.as_slice().to_vec()), false),
            _ => return Err(ExcType::json_loads_type_error(&value.py_type_name(vm))),
        },
        _ => return Err(ExcType::json_loads_type_error(&value.py_type_name(vm))),
    };
    if is_str && bytes.starts_with(UTF8_BOM) {
        Err(ExcType::json_decode_error(
            "Unexpected UTF-8 BOM (decode using utf-8-sig)",
            &bytes,
            1,
            1,
            0,
        ))
    } else {
        Ok(bytes)
    }
}

/// The UTF-8 encoding of U+FEFF, the byte order mark.
const UTF8_BOM: &[u8] = b"\xef\xbb\xbf";

/// Parses raw JSON bytes using `jiter` and converts the result to a Monty value.
///
/// The VM's per-run string cache is temporarily extracted so that it can be
/// passed alongside the VM through the recursive parse functions without
/// borrow conflicts. It is always restored before returning.
///
/// Syntax errors are wrapped in `json.JSONDecodeError` using the same
/// line/column/character suffix as CPython.
fn parse_json_bytes(bytes: &[u8], hooks: &NumberHooks<'_>, vm: &mut VM<'_>) -> RunResult<Value> {
    let bytes = bytes.strip_prefix(UTF8_BOM).unwrap_or(bytes);
    let mut jiter = Jiter::new(bytes).with_allow_inf_nan();
    // Take the cache out of the VM so we can pass it alongside &mut VM
    // without conflicting borrows. `mem::take` leaves `Default` in its place.
    let mut cache = mem::take(&mut vm.json_string_cache);
    let result = parse_json_value(&mut jiter, 0, &mut cache, hooks, vm);
    // Always restore the cache before returning, regardless of success/failure.
    vm.json_string_cache = cache;
    let value = result.map_err(|error| match error {
        JsonLoadError::Parse(error) => json_number_out_of_range_to_run_error(&error, bytes)
            .unwrap_or_else(|| json_error_to_run_error(&error, bytes)),
        JsonLoadError::Run(error) => error,
    })?;
    // The successfully parsed `value` must be dropped via `drop_with` if
    // `finish()` detects trailing data — a plain `?` would leak its refcount.
    if let Err(error) = jiter.finish() {
        value.drop_with(vm);
        return Err(json_error_to_run_error(&error, bytes));
    }
    Ok(value)
}

/// Parses the next JSON value from a `Jiter` and converts it into a Monty value.
///
/// Strings are allocated immediately because `jiter` may reuse its internal
/// tape buffer on the next parser step.
fn parse_json_value(
    jiter: &mut Jiter<'_>,
    depth: usize,
    cache: &mut JsonStringCache,
    hooks: &NumberHooks<'_>,
    vm: &mut VM<'_>,
) -> ParseResult<Value> {
    let peek = jiter.peek()?;
    parse_json_value_from_peek(peek, jiter, depth, cache, hooks, vm)
}

/// Converts a peeked JSON token into a Monty value.
///
/// The caller provides the `Peek` so container iteration can avoid reparsing
/// the next token after `array_step()`.
fn parse_json_value_from_peek(
    peek: Peek,
    jiter: &mut Jiter<'_>,
    depth: usize,
    cache: &mut JsonStringCache,
    hooks: &NumberHooks<'_>,
    vm: &mut VM<'_>,
) -> ParseResult<Value> {
    match peek {
        Peek::Null => {
            jiter.known_null()?;
            Ok(Value::None)
        }
        Peek::True | Peek::False => jiter.known_bool(peek).map(Value::Bool).map_err(Into::into),
        Peek::String => Ok(allocate_cached_string(parse_json_string(jiter)?, cache, vm.heap)),
        Peek::Array => parse_json_array(jiter, depth, cache, hooks, vm),
        Peek::Object => parse_json_object(jiter, depth, cache, hooks, vm),
        _ if peek.is_num() => parse_json_number(peek, jiter, hooks, vm),
        _ => Err(JsonLoadError::Parse(JiterError {
            error_type: JiterErrorType::JsonError(JsonErrorType::ExpectedSomeValue),
            index: jiter.current_index(),
        })),
    }
}

/// Caches strings of 16–64 UTF-8 bytes and allocates other strings directly.
fn allocate_cached_string(s: String, cache: &mut JsonStringCache, heap: &HeapReader<'_>) -> Value {
    if s.len() <= 15 {
        // Empty and single-char strings are interned; 2–15 byte strings are inline.
        Value::from_str(s, heap.heap())
    } else {
        cache.get_or_allocate(s, heap)
    }
}

/// Parses a JSON number into the corresponding Monty numeric value.
///
/// Oversized integers that exceed Monty's digit limit are rejected with a `ValueError`.
/// A decode hook receives the token text instead.
fn parse_json_number(
    peek: Peek,
    jiter: &mut Jiter<'_>,
    hooks: &NumberHooks<'_>,
    vm: &mut VM<'_>,
) -> ParseResult<Value> {
    let start = jiter.current_index();
    // Parse to bytes so that we can check the digit count before any BigInt allocation occurs.
    let token = jiter.known_number_bytes(peek)?;
    let is_integer = is_json_integer_token(token);
    let is_constant = matches!(token.first(), Some(b'N' | b'I')) || token.starts_with(b"-I");
    let hook = if is_constant {
        hooks.constant
    } else if is_integer {
        hooks.int
    } else {
        hooks.float
    };
    if let Some(hook) = hook {
        let text = String::from_utf8_lossy(token).into_owned();
        let text = Value::from_str(text, vm.heap);
        return Ok(vm.evaluate_function(hook, ArgValues::One(text))?);
    }
    if is_integer {
        let digit_count = decimal_digit_count_ascii(token);
        check_decimal_digit_count(digit_count).map_err(JsonLoadError::Run)?;
    }
    // `known_number_bytes` already validated the token, so `NumberAny::from_bytes`
    // only re-parses the same byte range. Errors here are mapped back into the
    // outer document's coordinate space so `json_error_to_run_error` reports
    // the correct line/column.
    let number = NumberAny::from_bytes(token, true).map_err(|error| {
        JsonLoadError::Parse(JiterError {
            error_type: JiterErrorType::JsonError(error.error_type),
            index: start + error.index,
        })
    })?;
    match number {
        NumberAny::Int(NumberInt::Int(value)) => Ok(Value::Int(value)),
        NumberAny::Int(NumberInt::BigInt(value)) => Ok(LongInt::new(value).into_value(vm.heap)),
        NumberAny::Float(value) => Ok(Value::Float(value)),
    }
}

/// Parses a JSON array and allocates the resulting Monty list directly.
///
/// Elements are converted one by one as the iterator advances, avoiding any
/// intermediate `JsonValue` tree.
fn parse_json_array(
    jiter: &mut Jiter<'_>,
    depth: usize,
    cache: &mut JsonStringCache,
    hooks: &NumberHooks<'_>,
    vm: &mut VM<'_>,
) -> ParseResult<Value> {
    check_json_recursion_limit(jiter, depth)?;

    let Some(mut next) = jiter.known_array()? else {
        return Ok(Value::allocate(List::new(Vec::new()), vm.heap));
    };

    let values = Vec::new();
    let mut values_guard = DropGuard::new(values, vm);
    loop {
        let (values, vm) = values_guard.as_parts_mut();
        // The buffer check below cannot see what the elements themselves cost:
        // `[{},{},...]` turns every three source bytes into a heap entry.
        vm.heap
            .tracker()
            .check_memory_time_every(values.len())
            .map_err(RunError::from)?;
        let value = parse_json_value_from_peek(next, jiter, depth + 1, cache, hooks, vm)?;
        // The whole parse runs inside one native call, so this doubling is the only
        // thing between a graceful `MemoryError` and an allocation past the allocator's
        // hard-limit headroom. Checked behind the element so it is weighed against
        // usage that counts the element, with the guard releasing it on a refusal.
        let mut value_guard = DropGuard::new(value, vm);
        value_guard
            .ctx()
            .heap
            .tracker()
            .check_growth(values.len(), values.capacity(), VALUE_SIZE)
            .map_err(RunError::from)?;
        values.push(value_guard.into_inner());
        let Some(array_peek) = jiter.array_step()? else {
            break;
        };
        next = array_peek;
    }

    let values = values_guard.into_inner();
    Ok(Value::allocate(List::new(values), vm.heap))
}

/// Parses a JSON string and immediately copies it into an owned `String`.
///
/// `Jiter` may reuse its internal tape for the next decoded string, so callers
/// must not hold onto the borrowed `&str` beyond the current parser step.
fn parse_json_string(jiter: &mut Jiter<'_>) -> ParseResult<String> {
    Ok(jiter.known_str().map(ToOwned::to_owned)?)
}

/// Parses a JSON object and allocates the resulting Monty dict directly.
///
/// Keys are allocated before parsing their values because `jiter` may reuse its
/// temporary string storage on the next parser step.
fn parse_json_object(
    jiter: &mut Jiter<'_>,
    depth: usize,
    cache: &mut JsonStringCache,
    hooks: &NumberHooks<'_>,
    vm: &mut VM<'_>,
) -> ParseResult<Value> {
    check_json_recursion_limit(jiter, depth)?;

    let Some(mut key) = parse_first_object_key(jiter)? else {
        return Ok(Value::allocate(Dict::new(), vm.heap));
    };

    let mut dict_guard = DropGuard::new(Dict::new(), vm);
    {
        let (dict, vm) = dict_guard.as_parts_mut();
        loop {
            let mut key_guard = DropGuard::new(allocate_cached_string(key, cache, vm.heap), &mut *vm);
            let value = parse_json_value(jiter, depth + 1, cache, hooks, key_guard.ctx())?;
            let (key_value, vm) = key_guard.into_parts();
            if let Some(old_value) = dict.set_json_string_key(key_value, value, vm)? {
                old_value.drop_with(vm);
            }

            let Some(next_key) = parse_next_object_key(jiter)? else {
                break;
            };
            key = next_key;
        }
    }

    let dict = dict_guard.into_inner();
    Ok(Value::allocate(dict, vm.heap))
}

/// Parses the first key of a JSON object and copies it into owned storage.
///
/// Returning `None` indicates an empty object.
fn parse_first_object_key(jiter: &mut Jiter<'_>) -> ParseResult<Option<String>> {
    Ok(jiter.known_object().map(|key| key.map(ToOwned::to_owned))?)
}

/// Parses the next key of a JSON object and copies it into owned storage.
///
/// Returning `None` indicates that the object has no more items.
fn parse_next_object_key(jiter: &mut Jiter<'_>) -> ParseResult<Option<String>> {
    Ok(jiter.next_key().map(|key| key.map(ToOwned::to_owned))?)
}

/// Rejects JSON that nests arrays/objects more deeply than Monty supports.
///
/// The limit matches `jiter`'s `JsonValue` parser so this lower-level iterator
/// implementation preserves the same stack-safety boundary.
fn check_json_recursion_limit(jiter: &Jiter<'_>, depth: usize) -> ParseResult<()> {
    if depth >= JSON_RECURSION_LIMIT {
        return Err(JsonLoadError::Parse(JiterError {
            error_type: JiterErrorType::JsonError(JsonErrorType::RecursionLimitExceeded),
            index: jiter.current_index(),
        }));
    }
    Ok(())
}

/// Converts `jiter`'s oversized-integer parse error into CPython's digit-limit
/// `ValueError` when the offending token is a decimal integer literal.
fn json_number_out_of_range_to_run_error(error: &JiterError, bytes: &[u8]) -> Option<RunError> {
    if error.error_type != JiterErrorType::JsonError(JsonErrorType::NumberOutOfRange) {
        return None;
    }

    let token = slice_json_number_around(bytes, error.index);
    if !is_json_integer_token(token) {
        return None;
    }

    let digit_count = decimal_digit_count_ascii(token);
    check_decimal_digit_count(digit_count).err()
}

/// Returns whether a raw JSON number token is an integer literal rather than a
/// float or exponent form.
fn is_json_integer_token(token: &[u8]) -> bool {
    !token.is_empty() && !token.contains(&b'.') && !token.contains(&b'e') && !token.contains(&b'E')
}

/// Returns the JSON number token that surrounds `index`.
///
/// `jiter` reports `NumberOutOfRange` at or just after the failing position, so
/// this scans outward to recover the original token for CPython-compatible
/// integer digit-limit handling.
fn slice_json_number_around(bytes: &[u8], index: usize) -> &[u8] {
    let mut start = index.min(bytes.len());
    while start > 0 && is_json_number_byte(bytes[start - 1]) {
        start -= 1;
    }

    let mut end = index.min(bytes.len());
    while end < bytes.len() && is_json_number_byte(bytes[end]) {
        end += 1;
    }

    &bytes[start..end]
}

/// Returns whether `byte` can appear in a JSON number token.
fn is_json_number_byte(byte: u8) -> bool {
    matches!(byte, b'0'..=b'9' | b'+' | b'-' | b'.' | b'e' | b'E')
}

/// Converts a `jiter` parse error into `json.JSONDecodeError`.
///
/// `jiter` exposes the error byte index; [`error_coordinates`] converts it to
/// the character-based `pos`/`lineno`/`colno` CPython reports.
fn json_error_to_run_error(error: &JiterError, bytes: &[u8]) -> RunError {
    if let Some((message, index)) = malformed_token_error(&error.error_type, bytes, error.index) {
        let (pos, line, column) = error_coordinates(bytes, index);
        return ExcType::json_decode_error(message, bytes, line, column, pos);
    }
    let (message, index) = match &error.error_type {
        JiterErrorType::JsonError(JsonErrorType::KeyMustBeAString) => (
            "Expecting property name enclosed in double quotes".to_owned(),
            error.index,
        ),
        JiterErrorType::JsonError(JsonErrorType::TrailingComma) => {
            let comma_index = find_trailing_comma_index(bytes, error.index).unwrap_or(error.index);
            let message = match bytes
                .get(comma_index.saturating_add(1)..)
                .and_then(|rest| rest.iter().copied().find(|byte| !byte.is_ascii_whitespace()))
            {
                Some(b'}') => "Illegal trailing comma before end of object",
                Some(b']') => "Illegal trailing comma before end of array",
                _ => "trailing comma",
            };
            (message.to_owned(), comma_index)
        }
        JiterErrorType::JsonError(JsonErrorType::EofWhileParsingString) => (
            "Unterminated string starting at".to_owned(),
            find_unterminated_string_start(bytes, error.index).unwrap_or(error.index),
        ),
        JiterErrorType::JsonError(JsonErrorType::EofWhileParsingValue | JsonErrorType::ExpectedSomeValue) => {
            ("Expecting value".to_owned(), error.index)
        }
        JiterErrorType::JsonError(JsonErrorType::ExpectedColon) => ("Expecting ':' delimiter".to_owned(), error.index),
        JiterErrorType::JsonError(
            JsonErrorType::ExpectedListCommaOrEnd
            | JsonErrorType::ExpectedObjectCommaOrEnd
            | JsonErrorType::EofWhileParsingList
            | JsonErrorType::EofWhileParsingObject,
        ) => ("Expecting ',' delimiter".to_owned(), error.index),
        JiterErrorType::JsonError(JsonErrorType::InvalidEscape) => {
            let escape_index = find_string_escape_start(bytes, error.index).unwrap_or(error.index);
            let is_unicode_escape = bytes.get(escape_index.saturating_add(1)) == Some(&b'u');
            let message = if is_unicode_escape {
                "Invalid \\uXXXX escape"
            } else {
                "Invalid \\escape"
            };
            let index = if is_unicode_escape {
                escape_index.saturating_add(1)
            } else {
                escape_index
            };
            (message.to_owned(), index)
        }
        JiterErrorType::JsonError(JsonErrorType::TrailingCharacters) => ("Extra data".to_owned(), error.index),
        JiterErrorType::JsonError(JsonErrorType::ControlCharacterWhileParsingString) => {
            ("Invalid control character at".to_owned(), error.index)
        }
        JiterErrorType::JsonError(error_type) => (error_type.to_string(), error.index),
        JiterErrorType::WrongType { .. } => (error.error_type.to_string(), error.index),
    };
    let (pos, line, column) = error_coordinates(bytes, index);
    ExcType::json_decode_error(&message, bytes, line, column, pos)
}

/// CPython's error for a malformed number or literal such as `01`, `1.`, `-`,
/// `nul` or `nan`, which `jiter` reports where its own scanner stops, in its own words.
///
/// CPython's scanner takes the longest valid number (or a complete `null`,
/// `true`, `false`, `NaN`, `Infinity`, `-Infinity`) at the token start as the
/// value and reports what follows it: `Extra data` for a top-level value,
/// `Expecting ',' delimiter` inside an array or object. When nothing valid
/// starts there it reports `Expecting value` at the token start.
fn malformed_token_error(error_type: &JiterErrorType, bytes: &[u8], index: usize) -> Option<(&'static str, usize)> {
    if !matches!(
        error_type,
        JiterErrorType::JsonError(
            JsonErrorType::InvalidNumber
                | JsonErrorType::ExpectedSomeIdent
                | JsonErrorType::EofWhileParsingValue
                | JsonErrorType::ExpectedSomeValue
        )
    ) {
        return None;
    }
    let index = index.min(bytes.len());
    let start = bytes[..index]
        .iter()
        .rposition(|&byte| !is_json_token_byte(byte))
        .map_or(0, |i| i + 1);
    // Only the valid prefix at `start` matters, so the rest of a long rejected
    // token is never scanned; the backward scan above covers bytes jiter already read.
    let token = &bytes[start..];
    let first = *token.first()?;
    let value_len = if first == b'-' || first.is_ascii_digit() {
        match json_number_prefix_len(token) {
            0 if token.starts_with(b"-Infinity") => 9,
            len => len,
        }
    } else if first.is_ascii_alphabetic() {
        [&b"null"[..], b"true", b"false", b"NaN", b"Infinity"]
            .into_iter()
            .find(|literal| token.starts_with(literal))
            .map_or(0, <[u8]>::len)
    } else {
        return None;
    };
    if value_len == 0 {
        return Some(("Expecting value", start));
    }
    let is_top_level = bytes[..start]
        .iter()
        .all(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r'));
    let message = if is_top_level {
        "Extra data"
    } else {
        "Expecting ',' delimiter"
    };
    Some((message, start + value_len))
}

/// Returns whether `byte` can be part of a JSON number or literal token.
fn is_json_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.')
}

/// Length of the longest JSON number at the start of `token`, following
/// CPython's `-?(?:0|[1-9]\d*)(\.\d+)?([eE][-+]?\d+)?`; 0 when none matches.
fn json_number_prefix_len(token: &[u8]) -> usize {
    let digits_from = |from: usize| {
        token
            .get(from..)
            .map_or(0, |rest| rest.iter().take_while(|byte| byte.is_ascii_digit()).count())
    };
    let mut len = usize::from(token.first() == Some(&b'-'));
    match token.get(len) {
        Some(b'0') => len += 1,
        Some(b'1'..=b'9') => len += digits_from(len),
        _ => return 0,
    }
    if token.get(len) == Some(&b'.') {
        let fraction = digits_from(len + 1);
        if fraction > 0 {
            len += 1 + fraction;
        }
    }
    if matches!(token.get(len), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(token.get(len + 1), Some(b'+' | b'-')));
        let exponent = digits_from(len + 1 + sign);
        if exponent > 0 {
            len += 1 + sign + exponent;
        }
    }
    len
}

/// CPython-style error coordinates `(pos, lineno, colno)` for a byte offset
/// into `bytes`: `pos` counts characters (UTF-8 sequence starts, not bytes),
/// and `colno` is characters since the last newline + 1 — locked to `pos`
/// exactly as `json.JSONDecodeError.__init__` derives them from `doc`.
///
/// This deliberately replaces `jiter`'s `error_position`, which counts bytes
/// (wrong for multibyte documents) and clamps at end of input (wrong column
/// for EOF errors).
fn error_coordinates(bytes: &[u8], byte_index: usize) -> (usize, usize, usize) {
    let prefix = &bytes[..byte_index.min(bytes.len())];
    let mut pos = 0;
    let mut lineno = 1;
    let mut column_chars = 0;
    for &byte in prefix {
        // a character starts at every byte that is not a UTF-8 continuation byte
        if !matches!(byte, 0x80..=0xBF) {
            pos += 1;
            column_chars += 1;
        }
        if byte == b'\n' {
            lineno += 1;
            column_chars = 0;
        }
    }
    (pos, lineno, column_chars + 1)
}

/// Finds the opening quote for an unterminated JSON string.
///
/// `jiter` reports the error at the EOF position, but CPython formats this
/// specific error using the location of the starting quote instead.
fn find_unterminated_string_start(bytes: &[u8], end_index: usize) -> Option<usize> {
    let mut in_string = false;
    let mut escaped = false;
    let mut string_start = None;

    for (index, byte) in bytes.iter().copied().enumerate().take(end_index) {
        if !in_string {
            if byte == b'"' {
                in_string = true;
                string_start = Some(index);
            }
            continue;
        }

        if escaped {
            escaped = false;
            continue;
        }

        match byte {
            b'\\' => escaped = true,
            b'"' => {
                in_string = false;
                string_start = None;
            }
            _ => {}
        }
    }

    if in_string { string_start } else { None }
}

/// Finds the comma that triggered a trailing-comma error.
///
/// `jiter` reports the error at the closing delimiter after any intervening
/// whitespace, while CPython points at the comma itself.
fn find_trailing_comma_index(bytes: &[u8], end_index: usize) -> Option<usize> {
    bytes
        .get(..end_index)?
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .filter(|&index| bytes[index] == b',')
}

/// Finds the start of the current JSON escape sequence.
///
/// CPython reports invalid escape errors at the `\` for generic escapes and at
/// the `u` for malformed `\uXXXX` escapes.
fn find_string_escape_start(bytes: &[u8], end_index: usize) -> Option<usize> {
    find_unterminated_string_start(bytes, end_index).and_then(|string_start| {
        bytes
            .get(string_start.saturating_add(1)..end_index)?
            .iter()
            .rposition(|byte| *byte == b'\\')
            .map(|relative_index| string_start + 1 + relative_index)
    })
}
