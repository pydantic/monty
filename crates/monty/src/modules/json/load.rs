//! JSON parsing support for `json.loads()` and `json.load()`.
//!
//! This module owns conversion from JSON bytes into Monty runtime values,
//! including CPython-compatible `JSONDecodeError` construction. `load` reads
//! the file object (see [`FileTarget`]) and parses what it returns.

use std::{borrow::Cow, mem};

use jiter::{Jiter, JiterError, JiterErrorType, JsonErrorType, NumberAny, NumberInt, Peek};

use super::{JsonFunctions, JsonStringCache, fp::FileTarget};
use crate::{
    args::{ArgValues, FromArgs, KwargsValues},
    bytecode::{CallResult, VM},
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    heap::{ContainsHeap, DropGuard, DropWithContext, HeapData, HeapId, HeapReadOutput, HeapReader},
    intern::StaticStrings,
    modules::ModuleFunctions,
    os_dispatch::PostConversionEffect,
    types::{
        Dict, List, LongInt, PyTrait,
        bytes::copy_buffer,
        file::apply_buffer_store,
        list::ListBuilder,
        long_int::{check_decimal_digit_count, decimal_digit_count_ascii},
    },
    value::Value,
};

/// Internal error used while building Monty values from streamed JSON.
///
/// JSON syntax failures remain as raw `JiterError` values until
/// `parse_json_bytes()`, while ordinary VM/runtime failures still propagate
/// immediately without being misreported as `JSONDecodeError`.
pub(crate) enum JsonLoadError {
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
/// `object_hook` and `array_hook` transform decoded objects and arrays whenever
/// they are not `None`. `parse_float`, `parse_int`, and `parse_constant`
/// receive the source text of their respective tokens when truthy. `cls` and
/// `object_pairs_hook` are unsupported.
pub(super) fn call_loads(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let JsonLoadsArgs {
        s,
        object_hook,
        parse_float,
        parse_int,
        parse_constant,
        array_hook,
    } = JsonLoadsArgs::from_args(args, vm)?;
    let raw_hooks = [object_hook, parse_float, parse_int, parse_constant, array_hook];
    defer_drop!(raw_hooks, vm);
    defer_drop_mut!(s, vm);
    let bytes = json_input_bytes(s, vm)?;
    let hooks = resolve_hooks(raw_hooks, vm)?;
    parse_json_bytes(&bytes, &hooks, vm)
}

/// Callbacks that override the default conversion of JSON containers, numbers, and constants.
#[derive(Default)]
struct DecodeHooks<'a> {
    object: Option<&'a Value>,
    float: Option<&'a Value>,
    int: Option<&'a Value>,
    constant: Option<&'a Value>,
    array: Option<&'a Value>,
}

/// Converts raw hook argument values into active decode hooks.
///
/// CPython checks `object_hook` and `array_hook` with `is not None`, while
/// `parse_float`, `parse_int`, and `parse_constant` use truthiness (`hook or default`).
fn resolve_hooks<'a>(raw_hooks: &'a [Value; 5], vm: &mut VM<'_>) -> RunResult<DecodeHooks<'a>> {
    let [object_hook, parse_float, parse_int, parse_constant, array_hook] = raw_hooks;
    Ok(DecodeHooks {
        object: (!matches!(object_hook, Value::None)).then_some(object_hook),
        float: parse_float.py_bool_sync(vm)?.then_some(parse_float),
        int: parse_int.py_bool_sync(vm)?.then_some(parse_int),
        constant: parse_constant.py_bool_sync(vm)?.then_some(parse_constant),
        array: (!matches!(array_hook, Value::None)).then_some(array_hook),
    })
}

/// Keyword names corresponding to the 5-element `raw_hooks` array.
const HOOK_KWARG_NAMES: [StaticStrings; 5] = [
    StaticStrings::ObjectHook,
    StaticStrings::ParseFloat,
    StaticStrings::ParseInt,
    StaticStrings::ParseConstant,
    StaticStrings::ArrayHook,
];

/// Builds replay arguments for `LoadThenCall` when `json.load()` suspends with hooks.
fn build_load_replay_args(fp: &Value, raw_hooks: &[Value; 5], vm: &VM<'_>) -> ArgValues {
    let kwargs: Vec<_> = HOOK_KWARG_NAMES
        .iter()
        .zip(raw_hooks.iter())
        .filter(|(_, value)| !matches!(value, Value::None))
        .map(|(&name, value)| (vm.interns.intern_static(name), value.clone_with_heap(vm.heap)))
        .collect();
    ArgValues::ArgsKargs {
        args: vec![fp.clone_with_heap(vm.heap)],
        kwargs: KwargsValues::Inline(kwargs),
    }
}

/// Argument shape for `json.loads(s, *, object_hook=None, parse_float=None, ...)`.
///
/// CPython's `loads` is a pure-Python `def loads(s, *, cls=None, …)`, so `s`
/// is positional-or-keyword (`json.loads(s='1')` works) and signature errors
/// use `style = def` wording. The unsupported CPython kwargs (`cls`,
/// `object_pairs_hook`, …) are left off this struct so the macro emits the
/// "unexpected keyword" error naming `JSONDecoder.__init__`, matching CPython.
#[derive(FromArgs)]
#[from_args(name = "loads", style = def, kwarg_error_name = "JSONDecoder.__init__")]
struct JsonLoadsArgs {
    s: Value,
    #[from_args(kw_only, default = Value::None)]
    object_hook: Value,
    #[from_args(kw_only, default = Value::None)]
    parse_float: Value,
    #[from_args(kw_only, default = Value::None)]
    parse_int: Value,
    #[from_args(kw_only, default = Value::None)]
    parse_constant: Value,
    #[from_args(kw_only, default = Value::None)]
    array_hook: Value,
}

/// Implements `json.load(fp, *, object_hook=None, parse_float=None, ...)`.
///
/// An unread `open()` handle suspends for the host's full-file read: without
/// hooks it arms [`PostConversionEffect::JsonLoad`]; with hooks it arms
/// [`PostConversionEffect::LoadThenCall`] so the replay parses with the hooks
/// intact. A loaded handle parses the rest of its buffer at once. Any other
/// object has its `read` attribute called synchronously.
pub(super) fn call_load(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let JsonLoadArgs {
        fp,
        object_hook,
        parse_float,
        parse_int,
        parse_constant,
        array_hook,
    } = JsonLoadArgs::from_args(args, vm)?;
    let raw_hooks = [object_hook, parse_float, parse_int, parse_constant, array_hook];
    defer_drop!(raw_hooks, vm);
    defer_drop!(fp, vm);
    match FileTarget::reader(fp, vm)? {
        FileTarget::OpenFile(file_id) => {
            let HeapReadOutput::OpenFile(mut file) = vm.heap.read(file_id) else {
                unreachable!("FileTarget::OpenFile points to an OpenFile")
            };
            let has_hooks = raw_hooks.iter().any(|value| !matches!(value, Value::None));
            if has_hooks {
                file.check_readable(vm)?;
                if file.needs_buffer_load(vm) {
                    let replay_args = build_load_replay_args(fp, raw_hooks, vm);
                    let effect = PostConversionEffect::LoadThenCall {
                        file_id: file.id(),
                        callable: Value::ModuleFunction(ModuleFunctions::Json(JsonFunctions::Load)),
                        args: replay_args,
                    };
                    return Ok(file.buffer_load_call(vm, effect));
                }
                let text = file.read_all(vm)?;
                parse_owned_with_hooks(text, raw_hooks, vm).map(CallResult::Value)
            } else {
                match file.read_all_with(vm, |file_id| PostConversionEffect::JsonLoad { file_id })? {
                    CallResult::Value(text) => parse_owned(text, vm).map(CallResult::Value),
                    suspended => Ok(suspended),
                }
            }
        }
        FileTarget::Stream(id) => {
            let text = FileTarget::call_stream(id, StaticStrings::Read, ArgValues::Empty, vm)?;
            parse_owned_with_hooks(text, raw_hooks, vm).map(CallResult::Value)
        }
        FileTarget::Method(read) => {
            defer_drop!(read, vm);
            let text = vm.evaluate_function(read, ArgValues::Empty)?;
            parse_owned_with_hooks(text, raw_hooks, vm).map(CallResult::Value)
        }
    }
}

/// `JsonLoad` resume: installs the host's content as the file buffer, exactly
/// as `fp.read()` would, then parses it.
pub(crate) fn apply_json_load(file_id: HeapId, result: Value, vm: &mut VM<'_>) -> RunResult<Value> {
    let text = apply_buffer_store(file_id, result, vm)?;
    parse_owned(text, vm)
}

/// Parses what `fp.read()` returned with no hooks, releasing it afterwards.
fn parse_owned(text: Value, vm: &mut VM<'_>) -> RunResult<Value> {
    defer_drop!(text, vm);
    let bytes = json_input_bytes(text, vm)?;
    parse_json_bytes(&bytes, &DecodeHooks::default(), vm)
}

/// Parses what `fp.read()` returned with decode hooks, releasing it afterwards.
fn parse_owned_with_hooks(text: Value, raw_hooks: &[Value; 5], vm: &mut VM<'_>) -> RunResult<Value> {
    defer_drop!(text, vm);
    let bytes = json_input_bytes(text, vm)?;
    let hooks = resolve_hooks(raw_hooks, vm)?;
    parse_json_bytes(&bytes, &hooks, vm)
}

/// Argument shape for `json.load(fp, *, object_hook=None, parse_float=None, ...)`,
/// a pure-Python `def` like [`JsonLoadsArgs`] with the same keyword policy.
#[derive(FromArgs)]
#[from_args(name = "load", style = def, kwarg_error_name = "JSONDecoder.__init__")]
struct JsonLoadArgs {
    fp: Value,
    #[from_args(kw_only, default = Value::None)]
    object_hook: Value,
    #[from_args(kw_only, default = Value::None)]
    parse_float: Value,
    #[from_args(kw_only, default = Value::None)]
    parse_int: Value,
    #[from_args(kw_only, default = Value::None)]
    parse_constant: Value,
    #[from_args(kw_only, default = Value::None)]
    array_hook: Value,
}

/// Extracts JSON input bytes, rejecting a leading BOM in `str` input.
fn json_input_bytes<'a, 'h: 'a>(value: &'a Value, vm: &VM<'h>) -> RunResult<Cow<'a, [u8]>> {
    let (bytes, is_str): (Cow<'_, [u8]>, bool) = match value {
        Value::InternString(string_id) => (Cow::Borrowed(vm.interns.get_str(*string_id).as_bytes()), true),
        Value::InlineString(text) => (Cow::Borrowed(text.as_str().as_bytes()), true),
        Value::InternBytes(bytes_id) => (Cow::Borrowed(vm.interns.get_bytes(*bytes_id)), false),
        Value::Ref(heap_id) => match vm.heap.get(*heap_id) {
            HeapData::Str(s) => (Cow::Owned(copy_buffer(s.as_str().as_bytes(), vm.heap)?), true),
            HeapData::Bytes(b) => (Cow::Owned(copy_buffer(b.as_slice(), vm.heap)?), false),
            HeapData::ByteArray(b) => (Cow::Owned(copy_buffer(b.as_slice(), vm.heap)?), false),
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
fn parse_json_bytes(bytes: &[u8], hooks: &DecodeHooks<'_>, vm: &mut VM<'_>) -> RunResult<Value> {
    let bytes = bytes.strip_prefix(UTF8_BOM).unwrap_or(bytes);
    let mut jiter = Jiter::new(bytes).with_allow_inf_nan();
    // Take the cache out of the VM so we can pass it alongside &mut VM
    // without conflicting borrows. `mem::take` leaves `Default` in its place.
    let mut cache = mem::take(&mut vm.json_string_cache);
    let result = parse_json_value(&mut jiter, 0, &mut cache, hooks, vm);
    // A decode hook can re-enter `json.loads` and populate the VM's cache.
    mem::replace(&mut vm.json_string_cache, cache).drop_with(vm.heap);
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

/// Builds the value of the JSON token `peek` names, consuming it from `jiter`,
/// with `json.loads`'s own conversions and limits; `depth` is the nesting
/// the token already sits at. For callers that stream a document themselves
/// (pydantic's JSON validation) and need one sub-tree as a value: an error
/// report, or an `Any`.
pub(crate) fn materialize_json_value(
    peek: Peek,
    jiter: &mut Jiter<'_>,
    depth: usize,
    vm: &mut VM<'_>,
) -> Result<Value, JsonLoadError> {
    let hooks = DecodeHooks::default();
    let mut cache = mem::take(&mut vm.json_string_cache);
    let result = parse_json_value_from_peek(peek, jiter, depth, &mut cache, &hooks, vm);
    mem::replace(&mut vm.json_string_cache, cache).drop_with(vm.heap);
    result
}

/// Parses the next JSON value from a `Jiter` and converts it into a Monty value.
///
/// Strings are allocated immediately because `jiter` may reuse its internal
/// tape buffer on the next parser step.
fn parse_json_value(
    jiter: &mut Jiter<'_>,
    depth: usize,
    cache: &mut JsonStringCache,
    hooks: &DecodeHooks<'_>,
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
    hooks: &DecodeHooks<'_>,
    vm: &mut VM<'_>,
) -> ParseResult<Value> {
    match peek {
        Peek::Null => {
            jiter.known_null()?;
            Ok(Value::None)
        }
        // drop-lint: ignore call std::result::Result<value::Value, jiter::JiterError> -- TODO: triage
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
    hooks: &DecodeHooks<'_>,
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
/// intermediate `JsonValue` tree. When `array_hook` is set, the finished list
/// is passed to it and its return value replaces the list.
fn parse_json_array(
    jiter: &mut Jiter<'_>,
    depth: usize,
    cache: &mut JsonStringCache,
    hooks: &DecodeHooks<'_>,
    vm: &mut VM<'_>,
) -> ParseResult<Value> {
    let list = match jiter.known_array()? {
        None => List::empty(vm.heap),
        Some(mut next) => {
            check_json_recursion_limit(jiter, depth)?;
            let tracker = vm.heap.tracker();
            let mut values_guard = DropGuard::new(ListBuilder::new(tracker), vm);
            let (values, vm) = values_guard.as_parts_mut();
            loop {
                tracker.check_memory_time_every(values.len()).map_err(RunError::from)?;
                let value = parse_json_value_from_peek(next, jiter, depth + 1, cache, hooks, vm)?;
                values.push(value, vm.heap)?;
                let Some(peek) = jiter.array_step()? else {
                    break;
                };
                next = peek;
            }
            let (values, vm) = values_guard.into_parts();
            values.finish(vm.heap)
        }
    };
    if let Some(hook) = hooks.array {
        Ok(vm.evaluate_function(hook, ArgValues::One(list))?)
    } else {
        Ok(list)
    }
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
/// temporary string storage on the next parser step. When `object_hook` is set,
/// the finished dict is passed to it and its return value replaces the dict.
fn parse_json_object(
    jiter: &mut Jiter<'_>,
    depth: usize,
    cache: &mut JsonStringCache,
    hooks: &DecodeHooks<'_>,
    vm: &mut VM<'_>,
) -> ParseResult<Value> {
    let dict_value = match parse_first_object_key(jiter)? {
        None => Value::allocate(Dict::new(), vm.heap),
        Some(mut key) => {
            // Peeked before the limit check, so a refusal points at the first value as `jiter`'s parser does.
            let mut peek = jiter.peek()?;
            check_json_recursion_limit(jiter, depth)?;

            let mut dict_guard = DropGuard::new(Dict::new(), vm);
            {
                let (dict, vm) = dict_guard.as_parts_mut();
                loop {
                    let mut key_guard = DropGuard::new(allocate_cached_string(key, cache, vm.heap), &mut *vm);
                    let value = parse_json_value_from_peek(peek, jiter, depth + 1, cache, hooks, key_guard.ctx())?;
                    let (key_value, vm) = key_guard.into_parts();
                    if let Some(old_value) = dict.set_json_string_key(key_value, value, vm)? {
                        old_value.drop_with(vm);
                    }

                    let Some(next_key) = parse_next_object_key(jiter)? else {
                        break;
                    };
                    key = next_key;
                    peek = jiter.peek()?;
                }
            }

            let dict = dict_guard.into_inner();
            Value::allocate(dict, vm.heap)
        }
    };
    if let Some(hook) = hooks.object {
        Ok(vm.evaluate_function(hook, ArgValues::One(dict_value))?)
    } else {
        Ok(dict_value)
    }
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
/// The rule is `jiter`'s `JsonValue` parser's, so this lower-level iterator
/// implementation (and pydantic's JSON validation, which shares the error)
/// preserves the same stack-safety boundary and reports it at the same
/// place: a non-empty container at the limit, at its first item.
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
    let (message, index) = error_message(error, bytes);
    let (pos, line, column) = error_coordinates(bytes, index);
    ExcType::json_decode_error(&message, bytes, line, column, pos)
}

/// CPython's message for a `jiter` error, and the byte index it points at.
fn error_message(error: &JiterError, bytes: &[u8]) -> (Cow<'static, str>, usize) {
    let JiterErrorType::JsonError(kind) = &error.error_type else {
        return (error.error_type.to_string().into(), error.index);
    };
    let at = |message: &'static str| (Cow::Borrowed(message), error.index);
    match kind {
        // `jiter` reports a malformed literal or number where it stopped reading, by what it was in.
        JsonErrorType::EofWhileParsingValue
        | JsonErrorType::EofWhileParsingList
        | JsonErrorType::EofWhileParsingObject
        | JsonErrorType::ExpectedSomeValue
        | JsonErrorType::ExpectedSomeIdent
        | JsonErrorType::InvalidNumber
            if let Some((message, index)) = malformed_token(bytes, error.index, true) =>
        {
            (Cow::Borrowed(message), index)
        }
        // A delimiter was due: only a token begun before the error was being read as a value.
        JsonErrorType::ExpectedListCommaOrEnd | JsonErrorType::ExpectedObjectCommaOrEnd
            if let Some((message, index)) = malformed_token(bytes, error.index, false) =>
        {
            (Cow::Borrowed(message), index)
        }
        JsonErrorType::KeyMustBeAString => at("Expecting property name enclosed in double quotes"),
        JsonErrorType::TrailingComma => {
            let comma_index = find_trailing_comma_index(bytes, error.index).unwrap_or(error.index);
            let message = match bytes
                .get(comma_index.saturating_add(1)..)
                .and_then(|rest| rest.iter().copied().find(|byte| !byte.is_ascii_whitespace()))
            {
                Some(b'}') => "Illegal trailing comma before end of object",
                Some(b']') => "Illegal trailing comma before end of array",
                _ => "trailing comma",
            };
            (Cow::Borrowed(message), comma_index)
        }
        JsonErrorType::EofWhileParsingString => (
            Cow::Borrowed("Unterminated string starting at"),
            find_unterminated_string_start(bytes, error.index).unwrap_or(error.index),
        ),
        JsonErrorType::EofWhileParsingValue
        | JsonErrorType::EofWhileParsingList
        | JsonErrorType::EofWhileParsingObject => at(eof_message(bytes, error.index)),
        JsonErrorType::ExpectedSomeValue => at("Expecting value"),
        JsonErrorType::ExpectedColon => at("Expecting ':' delimiter"),
        JsonErrorType::ExpectedListCommaOrEnd | JsonErrorType::ExpectedObjectCommaOrEnd => {
            at("Expecting ',' delimiter")
        }
        // CPython has no nesting limit, so where the first item is itself malformed it reports that.
        JsonErrorType::RecursionLimitExceeded => match scalar_error(bytes, error.index) {
            Some(inner) => error_message(&inner, bytes),
            None => at("recursion limit exceeded"),
        },
        JsonErrorType::InvalidEscape => {
            let escape_index = find_string_escape_start(bytes, error.index).unwrap_or(error.index);
            if bytes.get(escape_index.saturating_add(1)) == Some(&b'u') {
                (Cow::Borrowed("Invalid \\uXXXX escape"), escape_index.saturating_add(1))
            } else {
                (Cow::Borrowed("Invalid \\escape"), escape_index)
            }
        }
        JsonErrorType::TrailingCharacters => at("Extra data"),
        JsonErrorType::ControlCharacterWhileParsingString => at("Invalid control character at"),
        kind => (kind.to_string().into(), error.index),
    }
}

/// CPython's report for a malformed literal or number around `index`, which
/// CPython reads as the longest value the token starts with: `Expecting value`
/// at a token no value starts, else what it expected after that value. A token
/// starting at `index` itself counts only when `from_index`.
fn malformed_token(bytes: &[u8], index: usize, from_index: bool) -> Option<(&'static str, usize)> {
    let index = index.min(bytes.len());
    let start = bytes[..index]
        .iter()
        .rposition(|byte| !is_token_byte(*byte))
        .map_or(0, |before| before + 1);
    if start == index && !from_index {
        return None;
    }
    let after = start + value_prefix_len(&bytes[start..]);
    if !bytes.get(after).copied().is_some_and(is_token_byte) {
        None
    } else if after == start {
        Some(("Expecting value", start))
    } else {
        let message = match scan_context(bytes, after).open {
            Some(_) => "Expecting ',' delimiter",
            None => "Extra data",
        };
        Some((message, after))
    }
}

/// Whether `byte` can continue a bare token: a literal's letters or a number's characters.
fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-')
}

/// The length of the literal or number `token` starts with, as CPython's
/// scanner matches it; 0 when it starts none.
fn value_prefix_len(token: &[u8]) -> usize {
    const LITERALS: [&[u8]; 6] = [b"true", b"false", b"null", b"NaN", b"Infinity", b"-Infinity"];
    match LITERALS.iter().find(|literal| token.starts_with(literal)) {
        Some(literal) => literal.len(),
        None => number_prefix_len(token),
    }
}

/// The length of the number `token` starts with, by CPython's
/// `-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][-+]?[0-9]+)?`; 0 when it starts none.
fn number_prefix_len(token: &[u8]) -> usize {
    let digits = |from: usize| {
        token
            .get(from..)
            .map_or(0, |rest| rest.iter().take_while(|byte| byte.is_ascii_digit()).count())
    };
    let sign = usize::from(token.first() == Some(&b'-'));
    let integer = match token.get(sign) {
        Some(b'0') => 1,
        Some(b'1'..=b'9') => digits(sign),
        _ => 0,
    };
    if integer == 0 {
        return 0;
    }
    let mut end = sign + integer;
    if token.get(end) == Some(&b'.') {
        let fraction = digits(end + 1);
        if fraction > 0 {
            end += 1 + fraction;
        }
    }
    if matches!(token.get(end), Some(b'e' | b'E')) {
        let exponent_sign = usize::from(matches!(token.get(end + 1), Some(b'+' | b'-')));
        let exponent = digits(end + 1 + exponent_sign);
        if exponent > 0 {
            end += 1 + exponent_sign + exponent;
        }
    }
    end
}

/// CPython's message for input ending inside a container: `jiter` names the
/// container, CPython what it expected next, read here from the bytes before `index`.
fn eof_message(bytes: &[u8], index: usize) -> &'static str {
    let context = scan_context(bytes, index);
    match (context.open, context.prev) {
        (Some(b'['), Some(b'[' | b',')) | (Some(b'{'), Some(b':')) | (None, _) => "Expecting value",
        (Some(b'{'), Some(b'{' | b',')) => "Expecting property name enclosed in double quotes",
        (Some(b'{'), Some(b'"')) if context.key => "Expecting ':' delimiter",
        _ => "Expecting ',' delimiter",
    }
}

/// Where the parser stands at a byte offset, as [`scan_context`] reads it.
struct Context {
    /// The innermost open container, `[` or `{`.
    open: Option<u8>,
    /// The last byte outside a string that is not whitespace, `"` for a string.
    prev: Option<u8>,
    /// Whether that string was an object key.
    key: bool,
}

/// Scans `bytes` up to `index`, skipping strings, for [`Context`]. Only
/// error paths call it, and the recursion limit keeps the container stack short.
fn scan_context(bytes: &[u8], index: usize) -> Context {
    let mut open = Vec::new();
    let mut context = Context {
        open: None,
        prev: None,
        key: false,
    };
    let (mut in_string, mut escaped) = (false, false);
    for &byte in &bytes[..index.min(bytes.len())] {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => (in_string, context.prev) = (false, Some(b'"')),
                _ => {}
            }
            continue;
        }
        match byte {
            b'"' => {
                in_string = true;
                context.key = open.last() == Some(&b'{') && matches!(context.prev, Some(b'{' | b','));
            }
            b'[' | b'{' => open.push(byte),
            b']' | b'}' => drop(open.pop()),
            _ => {}
        }
        if byte != b'"' && !byte.is_ascii_whitespace() {
            context.prev = Some(byte);
        }
    }
    context.open = open.last().copied();
    context
}

/// The syntax error of a scalar starting at `index`, or `None` for a valid
/// scalar or a container, which only a parser without Monty's limit could read.
fn scalar_error(bytes: &[u8], index: usize) -> Option<JiterError> {
    let mut jiter = Jiter::new(bytes.get(index..)?).with_allow_inf_nan();
    let error = match jiter.peek() {
        Ok(Peek::Array | Peek::Object) => None,
        Ok(peek) => jiter.known_skip(peek).err(),
        Err(error) => Some(error),
    }?;
    Some(JiterError {
        index: index + error.index,
        ..error
    })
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
