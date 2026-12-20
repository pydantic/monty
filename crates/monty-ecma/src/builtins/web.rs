//! Web platform globals Node also provides: `atob`/`btoa`, `structuredClone`,
//! `crypto`, `performance` and `DOMException`, which they throw.

use std::fmt::Write as _;

use ahash::AHashMap;
use jiff::tz::TimeZone;
use monty_types::{DateTimeSource, OsFunctionCall, RandomStart, TimeCaller};

use super::{
    NativeFn, arg, collections, date, function, install_constructor, install_function, install_tag, plain_object,
    raw_object, regexp,
};
use crate::{
    error::{RunResult, Throw},
    heap::{ElementKind, HeapId, ObjectClass, PropFlags, PropertyKey, TypedArrayView},
    intern::StaticAtom,
    realm::ErrorKind,
    string::JsString,
    value::JsValue,
    vm::{Vm, host::OsAnswer},
};

pub(super) fn install(vm: &mut Vm<'_>, global: HeapId) {
    for native in [NativeFn::Atob, NativeFn::Btoa, NativeFn::StructuredClone] {
        install_function(vm, global, native);
    }
    let crypto = plain_object(vm);
    install_function(vm, crypto, NativeFn::CryptoGetRandomValues);
    install_function(vm, crypto, NativeFn::CryptoRandomUuid);
    install_tag(vm, crypto, "Crypto");
    super::install_value(vm, global, "crypto", JsValue::Ref(crypto), PropFlags::HIDDEN);
    let performance = plain_object(vm);
    install_function(vm, performance, NativeFn::PerformanceNow);
    install_tag(vm, performance, "Performance");
    super::install_value(vm, global, "performance", JsValue::Ref(performance), PropFlags::HIDDEN);

    let error_prototype = vm.session.realm.error_prototype;
    let prototype = raw_object(vm, Some(error_prototype));
    vm.session.realm.dom_exception_prototype = prototype;
    let name = vm.atom_value("Error");
    super::install_value(vm, prototype, "name", name, PropFlags::HIDDEN);
    install_tag(vm, prototype, "DOMException");
    install_constructor(vm, global, NativeFn::DomException, prototype);
}

// === DOMException ===

/// The legacy numeric `code` of a `DOMException` name, 0 for a newer name.
fn legacy_code(name: &str) -> u8 {
    match name {
        "IndexSizeError" => 1,
        "HierarchyRequestError" => 3,
        "WrongDocumentError" => 4,
        "InvalidCharacterError" => 5,
        "NoModificationAllowedError" => 7,
        "NotFoundError" => 8,
        "NotSupportedError" => 9,
        "InvalidStateError" => 11,
        "SyntaxError" => 12,
        "InvalidModificationError" => 13,
        "NamespaceError" => 14,
        "InvalidAccessError" => 15,
        "TypeMismatchError" => 17,
        "SecurityError" => 18,
        "NetworkError" => 19,
        "AbortError" => 20,
        "URLMismatchError" => 21,
        "QuotaExceededError" => 22,
        "TimeoutError" => 23,
        "InvalidNodeTypeError" => 24,
        "DataCloneError" => 25,
        _ => 0,
    }
}

/// A new `DOMException` (one owned reference).
fn new_dom_exception(vm: &mut Vm<'_>, name: &str, message: &str) -> JsValue {
    let proto = vm.session.realm.dom_exception_prototype;
    let error = vm.new_error_with_proto(proto, name, message);
    let JsValue::Ref(id) = error else {
        unreachable!("an error is an object")
    };
    let name_value = vm.atom_value(name);
    vm.define_with_flags(
        id,
        PropertyKey::Atom(StaticAtom::Name.id()),
        name_value,
        PropFlags::HIDDEN,
    );
    let code_key = super::key(vm, "code");
    vm.define_with_flags(
        id,
        code_key,
        JsValue::Number(f64::from(legacy_code(name))),
        PropFlags::HIDDEN,
    );
    error
}

/// Throws a `DOMException` named `name`.
pub(crate) fn dom_exception(vm: &mut Vm<'_>, name: &str, message: &str) -> Throw {
    Throw::Value(new_dom_exception(vm, name, message))
}

/// `new DOMException(message, nameOrOptions)`.
pub(super) fn dom_exception_constructor(
    vm: &mut Vm<'_>,
    _: &JsValue,
    args: &[JsValue],
    construct: bool,
) -> RunResult<JsValue> {
    if !construct {
        return Err(vm.type_error("Class constructor DOMException cannot be invoked without 'new'"));
    }
    let message = match arg(args, 0) {
        JsValue::Undefined => String::new(),
        value => vm.coerce_string(value)?.to_string_lossy(),
    };
    let options = arg(args, 1);
    let (name, cause) = if options.is_object() {
        let name_value = vm.get(options, PropertyKey::Atom(StaticAtom::Name.id()))?;
        let name = match name_value {
            JsValue::Undefined => Ok("Error".to_owned()),
            ref value => vm.coerce_string(value).map(|s| s.to_string_lossy()),
        };
        name_value.drop_with(&mut vm.session.heap);
        let cause_key = super::key(vm, "cause");
        let cause = if let JsValue::Ref(id) = options
            && vm.has_property(*id, cause_key)
        {
            Some(vm.get(options, cause_key)?)
        } else {
            None
        };
        (name?, cause)
    } else {
        let name = match options {
            JsValue::Undefined => "Error".to_owned(),
            value => vm.coerce_string(value)?.to_string_lossy(),
        };
        (name, None)
    };
    let error = new_dom_exception(vm, &name, &message);
    if let (Some(cause), JsValue::Ref(id)) = (cause, &error) {
        let cause_key = super::key(vm, "cause");
        vm.define_with_flags(*id, cause_key, cause, PropFlags::HIDDEN);
    }
    Ok(error)
}

// === atob / btoa ===

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// The string argument of `atob`/`btoa`, or Node's missing-argument error.
fn required_string(vm: &mut Vm<'_>, args: &[JsValue]) -> RunResult<JsString> {
    match args.first() {
        Some(value) => vm.coerce_string(value),
        None => Err(vm.type_error("The \"input\" argument must be specified")),
    }
}

/// `btoa(data)`: the base64 of a string of code units below 256.
pub(super) fn btoa(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let text = required_string(vm, args)?;
    let mut bytes = Vec::with_capacity(text.len());
    for unit in text.units() {
        match u8::try_from(unit) {
            Ok(byte) => bytes.push(byte),
            Err(_) => return Err(dom_exception(vm, "InvalidCharacterError", "Invalid character")),
        }
    }
    vm.tracker().check_allocation(bytes.len().div_ceil(3) * 4)?;
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let triple = chunk
            .iter()
            .enumerate()
            .fold(0u32, |acc, (i, b)| acc | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(BASE64[((triple >> (18 - 6 * i)) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    vm.alloc_string(JsString::from(out.as_str()))
}

/// `atob(data)`: decodes forgiving base64 (ASCII whitespace ignored, padding
/// optional) into a string of code units below 256.
pub(super) fn atob(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let text = required_string(vm, args)?;
    let mut digits: Vec<u8> = Vec::with_capacity(text.len());
    for unit in text.units() {
        match u8::try_from(unit) {
            Ok(b' ' | b'\t' | b'\n' | b'\x0C' | b'\r') => {}
            Ok(byte) => digits.push(byte),
            Err(_) => return Err(dom_exception(vm, "InvalidCharacterError", "Invalid character")),
        }
    }
    if digits.len().is_multiple_of(4) {
        for _ in 0..2 {
            if digits.last() == Some(&b'=') {
                digits.pop();
            }
        }
    }
    let mut values = Vec::with_capacity(digits.len());
    for digit in &digits {
        match BASE64.iter().position(|b| b == digit) {
            Some(value) => values.push(u32::try_from(value).expect("a base64 digit is below 64")),
            None => return Err(dom_exception(vm, "InvalidCharacterError", "Invalid character")),
        }
    }
    if values.len() % 4 == 1 {
        return Err(dom_exception(
            vm,
            "InvalidCharacterError",
            "The string to be decoded is not correctly encoded.",
        ));
    }
    let mut bytes = Vec::with_capacity(values.len() * 3 / 4);
    for chunk in values.chunks(4) {
        let joined = chunk
            .iter()
            .enumerate()
            .fold(0u32, |acc, (i, v)| acc | v << (18 - 6 * i));
        for i in 0..chunk.len() - 1 {
            bytes.push(joined.to_be_bytes()[1 + i]);
        }
    }
    vm.alloc_string(JsString::latin1(bytes))
}

// === crypto ===

/// Fills `bytes` with entropy: the OS's, or under a fixed seed the session
/// generator's, so seeded runs repeat (and are not secure).
fn fill_random(vm: &mut Vm<'_>, bytes: &mut [u8]) -> RunResult<()> {
    if let RandomStart::Seed(_) = vm.session.os_policy.random_start {
        for chunk in bytes.chunks_mut(8) {
            let JsValue::Number(value) = super::math::random(vm, &JsValue::Undefined, &[], false)? else {
                unreachable!("Math.random returns a number")
            };
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "Math.random is in [0, 1)"
            )]
            let word = (value * (1u64 << 53) as f64) as u64;
            chunk.copy_from_slice(&word.to_le_bytes()[..chunk.len()]);
        }
        Ok(())
    } else {
        getrandom::fill(bytes).map_err(|err| vm.internal_error(&format!("OS entropy unavailable: {err}")))
    }
}

/// `crypto.getRandomValues(typedArray)`: fills an integer typed array of at most 65,536 bytes.
pub(super) fn get_random_values(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let Some(target) = args.first() else {
        return Err(
            vm.type_error("Failed to execute 'getRandomValues' on 'Crypto': 1 argument required, but only 0 present.")
        );
    };
    let view = match target {
        JsValue::Ref(id) => vm.typed_view(*id),
        _ => None,
    };
    let Some(view) = view.filter(|view| !matches!(view.kind, ElementKind::Float32 | ElementKind::Float64)) else {
        return Err(dom_exception(
            vm,
            "TypeMismatchError",
            "The data argument must be an integer-type TypedArray",
        ));
    };
    let byte_length = view.length * view.kind.size();
    if byte_length > 65_536 {
        return Err(dom_exception(
            vm,
            "QuotaExceededError",
            "The requested length exceeds 65,536 bytes",
        ));
    }
    let mut bytes = vec![0u8; byte_length];
    fill_random(vm, &mut bytes)?;
    vm.buffer_bytes_mut(view.buffer)[view.offset..view.offset + byte_length].copy_from_slice(&bytes);
    Ok(target.clone_with_heap(&vm.session.heap))
}

/// `crypto.randomUUID()`: a version 4 UUID.
pub(super) fn random_uuid(vm: &mut Vm<'_>, _: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let mut bytes = [0u8; 16];
    fill_random(vm, &mut bytes)?;
    bytes[6] = (bytes[6] & 0x0F) | 0x40;
    bytes[8] = (bytes[8] & 0x3F) | 0x80;
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        let _ = write!(hex, "{byte:02x}");
    }
    let uuid = format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    );
    vm.alloc_string(JsString::from(uuid.as_str()))
}

// === performance ===

/// Milliseconds since the epoch with sub-millisecond precision, `None` when the host answers the clock.
pub(crate) fn precise_now(vm: &Vm<'_>) -> Option<f64> {
    match vm.session.os_policy.datetime {
        DateTimeSource::CallHost => None,
        source => Some(source.read().map_or(0.0, |utc| {
            TimeZone::UTC
                .to_timestamp(utc)
                .map_or(0.0, |ts| ts.as_nanosecond() as f64 / 1_000_000.0)
        })),
    }
}

/// Milliseconds since the session first read `performance.now()`.
pub(crate) fn since_origin(vm: &mut Vm<'_>, now: f64) -> f64 {
    now - *vm.session.time_origin.get_or_insert(now)
}

/// `performance.now()`: the time since the session's first reading, in milliseconds.
pub(super) fn performance_now(vm: &mut Vm<'_>, _: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    match precise_now(vm) {
        Some(now) => Ok(JsValue::Number(since_origin(vm, now))),
        None => Err(vm.os_call(OsFunctionCall::Time(TimeCaller::Time), OsAnswer::PerformanceNow)),
    }
}

// === structuredClone ===

/// How deep a clone may nest before it stops with a `RangeError`, as `JSON` does.
const MAX_CLONE_DEPTH: usize = 512;

/// `structuredClone(value)`: a deep copy keeping shared references and cycles.
/// Functions, symbols and host-specific objects cannot be cloned.
pub(super) fn structured_clone(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    if args.is_empty() {
        return Err(vm.type_error("The \"value\" argument must be specified"));
    }
    let mut memo = AHashMap::new();
    let result = clone_value(vm, &args[0], &mut memo, 0);
    for (_, copy) in memo {
        vm.session.heap.dec_ref(copy);
    }
    result
}

/// The copy of one value; `memo` holds one reference to each copy made so far.
fn clone_value(
    vm: &mut Vm<'_>,
    value: &JsValue,
    memo: &mut AHashMap<HeapId, HeapId>,
    depth: usize,
) -> RunResult<JsValue> {
    let id = match value {
        JsValue::Symbol(_) => {
            let shown = vm.inspect(value)?;
            return Err(dom_exception(
                vm,
                "DataCloneError",
                &format!("{shown} could not be cloned."),
            ));
        }
        JsValue::Ref(id) => *id,
        other => return Ok(other.clone_with_heap(&vm.session.heap)),
    };
    if let Some(copy) = memo.get(&id) {
        vm.session.heap.inc_ref(*copy);
        return Ok(JsValue::Ref(*copy));
    }
    if depth > MAX_CLONE_DEPTH {
        return Err(vm.range_error("Maximum call stack size exceeded"));
    }
    if vm.is_callable(value) {
        let source = function::proto_to_string(vm, value, &[], false)?;
        let shown = vm.string_of(&source).map_or_default(|s| s.to_string_lossy());
        source.drop_with(&mut vm.session.heap);
        return Err(dom_exception(
            vm,
            "DataCloneError",
            &format!("{shown} could not be cloned."),
        ));
    }
    let heap = &vm.session.heap;
    let shape = match vm.object(id).map(|o| &o.class) {
        Some(ObjectClass::Ordinary | ObjectClass::Arguments) => CloneShape::Plain,
        Some(ObjectClass::Array) => CloneShape::Array(vm.object(id).map_or(0, |o| o.elements.len())),
        Some(ObjectClass::Date(t)) => CloneShape::Date(*t),
        Some(ObjectClass::RegExp(data)) => CloneShape::RegExp(data.source.clone(), data.flags().canonical_string()),
        Some(ObjectClass::Map(data)) => CloneShape::Map(
            data.entries
                .iter()
                .flatten()
                .map(|e| (e.key.clone_with_heap(heap), e.value.clone_with_heap(heap)))
                .collect(),
            true,
        ),
        Some(ObjectClass::Set(data)) => CloneShape::Map(
            data.entries
                .iter()
                .flatten()
                .map(|e| (e.key.clone_with_heap(heap), JsValue::Undefined))
                .collect(),
            false,
        ),
        Some(ObjectClass::ArrayBuffer(data)) => CloneShape::Buffer(data.bytes.clone()),
        Some(ObjectClass::TypedArray(view)) => CloneShape::Typed(*view),
        Some(ObjectClass::Error) => CloneShape::Error,
        Some(ObjectClass::BoxedBool(b)) => CloneShape::Boxed(JsValue::Bool(*b)),
        Some(ObjectClass::BoxedNumber(n)) => CloneShape::Boxed(JsValue::Number(*n)),
        Some(ObjectClass::BoxedString(s)) => CloneShape::BoxedString(s.clone()),
        Some(
            ObjectClass::Url(_)
            | ObjectClass::SearchParams(_)
            | ObjectClass::TextEncoder
            | ObjectClass::TextDecoder { .. },
        ) => CloneShape::Platform,
        _ => CloneShape::Unsupported,
    };
    let copy = match shape {
        CloneShape::Unsupported => {
            let shown = vm.inspect_short(value)?;
            return Err(dom_exception(
                vm,
                "DataCloneError",
                &format!("{shown} could not be cloned."),
            ));
        }
        CloneShape::Platform => {
            return Err(dom_exception(
                vm,
                "DataCloneError",
                "Cannot clone object of unsupported type.",
            ));
        }
        CloneShape::Plain => {
            let JsValue::Ref(copy) = vm.new_object() else {
                unreachable!("an object")
            };
            remember(vm, memo, id, copy);
            copy_properties(vm, value, copy, memo, depth, false)?;
            copy
        }
        CloneShape::Array(length) => {
            let JsValue::Ref(copy) = vm.new_array((0..length).map(|_| JsValue::Hole).collect())? else {
                unreachable!("an array")
            };
            remember(vm, memo, id, copy);
            copy_properties(vm, value, copy, memo, depth, true)?;
            copy
        }
        CloneShape::Date(t) => {
            let JsValue::Ref(copy) = date::new_date(vm, t) else {
                unreachable!("a date")
            };
            remember(vm, memo, id, copy);
            copy
        }
        CloneShape::RegExp(source, flags) => {
            let source = vm.alloc_string(source)?;
            let flags = vm.alloc_string(JsString::from(flags.as_str()))?;
            let args = [source, flags];
            let made = regexp::constructor(vm, &JsValue::Undefined, &args, true);
            for arg in args {
                arg.drop_with(&mut vm.session.heap);
            }
            let JsValue::Ref(copy) = made? else {
                unreachable!("a regexp")
            };
            remember(vm, memo, id, copy);
            copy
        }
        CloneShape::Map(entries, is_map) => {
            let copy = collections::new_collection(vm, is_map);
            remember(vm, memo, id, copy);
            let mut failure = None;
            for (key, entry_value) in entries {
                if failure.is_none() {
                    let cloned = clone_value(vm, &key, memo, depth + 1).and_then(|k| {
                        match clone_value(vm, &entry_value, memo, depth + 1) {
                            Ok(v) => Ok((k, v)),
                            Err(err) => {
                                k.drop_with(&mut vm.session.heap);
                                Err(err)
                            }
                        }
                    });
                    match cloned {
                        Ok((k, v)) => {
                            if let Err(err) = collections::insert(vm, copy, is_map, k, v) {
                                failure = Some(err);
                            }
                        }
                        Err(err) => failure = Some(err),
                    }
                }
                key.drop_with(&mut vm.session.heap);
                entry_value.drop_with(&mut vm.session.heap);
            }
            if let Some(err) = failure {
                return Err(err);
            }
            copy
        }
        CloneShape::Buffer(bytes) => {
            vm.tracker().check_allocation(bytes.len())?;
            let copy = vm.new_array_buffer(bytes);
            remember(vm, memo, id, copy);
            copy
        }
        CloneShape::Typed(view) => {
            let JsValue::Ref(buffer) = clone_value(vm, &JsValue::Ref(view.buffer), memo, depth + 1)? else {
                unreachable!("a buffer")
            };
            let proto = vm.session.realm.typed_array_prototypes[view.kind.index()];
            let copy = vm.new_class_object(proto, ObjectClass::TypedArray(TypedArrayView { buffer, ..view }));
            remember(vm, memo, id, copy);
            copy
        }
        CloneShape::Error => clone_error(vm, value, id, memo, depth)?,
        CloneShape::BoxedString(string) => {
            let primitive = vm.alloc_string(string)?;
            let made = super::object::to_object(vm, &primitive);
            primitive.drop_with(&mut vm.session.heap);
            let JsValue::Ref(copy) = made? else {
                unreachable!("a boxed primitive")
            };
            remember(vm, memo, id, copy);
            copy
        }
        CloneShape::Boxed(primitive) => {
            let made = super::object::to_object(vm, &primitive);
            primitive.drop_with(&mut vm.session.heap);
            let JsValue::Ref(copy) = made? else {
                unreachable!("a boxed primitive")
            };
            remember(vm, memo, id, copy);
            copy
        }
    };
    vm.session.heap.inc_ref(copy);
    Ok(JsValue::Ref(copy))
}

/// What `structuredClone` copies an object as, read before anything is allocated.
enum CloneShape {
    Plain,
    Array(usize),
    Date(f64),
    RegExp(JsString, String),
    Map(Vec<(JsValue, JsValue)>, bool),
    Buffer(Vec<u8>),
    Typed(TypedArrayView),
    Error,
    Boxed(JsValue),
    BoxedString(JsString),
    Unsupported,
    Platform,
}

/// Records `copy` as the clone of `original`, the memo taking the creation reference.
fn remember(_vm: &mut Vm<'_>, memo: &mut AHashMap<HeapId, HeapId>, original: HeapId, copy: HeapId) {
    memo.insert(original, copy);
}

/// Copies the own enumerable string-keyed properties, reading through getters.
fn copy_properties(
    vm: &mut Vm<'_>,
    source: &JsValue,
    target: HeapId,
    memo: &mut AHashMap<HeapId, HeapId>,
    depth: usize,
    is_array: bool,
) -> RunResult<()> {
    let JsValue::Ref(source_id) = source else { return Ok(()) };
    for key in vm.own_keys(*source_id, true) {
        if let PropertyKey::Symbol(_) = key {
            continue;
        }
        if is_array && key == PropertyKey::Atom(StaticAtom::Length.id()) {
            continue;
        }
        let value = vm.get(source, key)?;
        let copy = clone_value(vm, &value, memo, depth + 1);
        value.drop_with(&mut vm.session.heap);
        let copy = copy?;
        vm.set(&JsValue::Ref(target), key, copy)?;
    }
    Ok(())
}

/// An error's copy: the same builtin kind (else `Error`), message, stack and cause.
fn clone_error(
    vm: &mut Vm<'_>,
    value: &JsValue,
    id: HeapId,
    memo: &mut AHashMap<HeapId, HeapId>,
    depth: usize,
) -> RunResult<HeapId> {
    let read = |vm: &mut Vm<'_>, atom: StaticAtom| -> RunResult<Option<String>> {
        let found = vm.get(value, PropertyKey::Atom(atom.id()))?;
        let text = vm.string_of(&found).map(|s| s.to_string_lossy());
        found.drop_with(&mut vm.session.heap);
        Ok(text)
    };
    let name = read(vm, StaticAtom::Name)?.unwrap_or_default();
    let kind = ErrorKind::ALL
        .into_iter()
        .find(|kind| kind.name() == name && *kind != ErrorKind::AggregateError)
        .unwrap_or(ErrorKind::Error);
    let message = if vm.has_own_id(id, PropertyKey::Atom(StaticAtom::Message.id())) {
        read(vm, StaticAtom::Message)?.unwrap_or_default()
    } else {
        String::new()
    };
    let stack = read(vm, StaticAtom::Stack)?;
    let proto = vm.session.realm.error_prototype(kind);
    let JsValue::Ref(copy) = vm.new_error_with_proto(proto, kind.name(), &message) else {
        unreachable!("an error")
    };
    remember(vm, memo, id, copy);
    if let Some(stack) = stack {
        let stack = vm.alloc_string(JsString::from(stack.as_str()))?;
        vm.define_with_flags(
            copy,
            PropertyKey::Atom(StaticAtom::Stack.id()),
            stack,
            PropFlags::HIDDEN,
        );
    }
    let cause_key = super::key(vm, "cause");
    if vm.has_own_id(id, cause_key) {
        let cause = vm.get(value, cause_key)?;
        let copied = clone_value(vm, &cause, memo, depth + 1);
        cause.drop_with(&mut vm.session.heap);
        vm.define_with_flags(copy, cause_key, copied?, PropFlags::HIDDEN);
    }
    Ok(copy)
}
