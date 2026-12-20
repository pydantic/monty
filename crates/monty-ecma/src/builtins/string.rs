//! `String` and `String.prototype`, over UTF-16 code units.

use std::{cmp::Ordering, slice};

use oxide_regexp::unicode::{self, normalize::NormalizationForm};

use super::{
    NativeFn, NativeImpl, arg, install_constructor, install_function, install_symbol_function, integer_arg, key,
    raw_object, regexp,
};
use crate::{
    error::RunResult,
    heap::{FunctionObject, HeapId, ObjectClass, PropFlags, PropertyKey},
    intern::WellKnownSymbol,
    string::JsString,
    value::JsValue,
    vm::{
        Vm,
        number::{index_u32, is_js_whitespace, number_to_string, to_uint32, to_usize},
    },
};

pub(super) fn install(vm: &mut Vm<'_>, global: HeapId) {
    let object_prototype = vm.session.realm.object_prototype;
    let prototype = raw_object(vm, Some(object_prototype));
    vm.object_mut(prototype).expect("object").class = ObjectClass::BoxedString(JsString::empty());
    vm.session.realm.string_prototype = prototype;
    for native in [
        NativeFn::StringProtoCharAt,
        NativeFn::StringProtoCharCodeAt,
        NativeFn::StringProtoCodePointAt,
        NativeFn::StringProtoIndexOf,
        NativeFn::StringProtoLastIndexOf,
        NativeFn::StringProtoIncludes,
        NativeFn::StringProtoStartsWith,
        NativeFn::StringProtoEndsWith,
        NativeFn::StringProtoSlice,
        NativeFn::StringProtoSubstring,
        NativeFn::StringProtoSubstr,
        NativeFn::StringProtoToUpperCase,
        NativeFn::StringProtoToLowerCase,
        NativeFn::StringProtoTrim,
        NativeFn::StringProtoTrimStart,
        NativeFn::StringProtoTrimEnd,
        NativeFn::StringProtoSplit,
        NativeFn::StringProtoRepeat,
        NativeFn::StringProtoPadStart,
        NativeFn::StringProtoPadEnd,
        NativeFn::StringProtoReplace,
        NativeFn::StringProtoReplaceAll,
        NativeFn::StringProtoMatch,
        NativeFn::StringProtoMatchAll,
        NativeFn::StringProtoSearch,
        NativeFn::StringProtoNormalize,
        NativeFn::StringProtoAt,
        NativeFn::StringProtoConcat,
        NativeFn::StringProtoToString,
        NativeFn::StringProtoLocaleCompare,
    ] {
        install_function(vm, prototype, native);
    }
    // `valueOf` is the same function as `toString`
    let value_of = vm.session.interns.intern_str("valueOf");
    let to_string = vm.session.interns.intern_str("toString");
    if let Ok(function) = vm.get(&JsValue::Ref(prototype), PropertyKey::Atom(to_string)) {
        vm.define_with_flags(prototype, PropertyKey::Atom(value_of), function, PropFlags::HIDDEN);
    }
    // Annex B names: the same functions under a second key
    for (alias, original) in [
        ("trimLeft", "trimStart"),
        ("trimRight", "trimEnd"),
        ("toLocaleUpperCase", "toUpperCase"),
        ("toLocaleLowerCase", "toLowerCase"),
    ] {
        let alias = vm.session.interns.intern_str(alias);
        let original = vm.session.interns.intern_str(original);
        if let Ok(function) = vm.get(&JsValue::Ref(prototype), PropertyKey::Atom(original)) {
            vm.define_with_flags(prototype, PropertyKey::Atom(alias), function, PropFlags::HIDDEN);
        }
    }
    install_symbol_function(vm, prototype, WellKnownSymbol::Iterator, NativeFn::StringProtoIterator);
    let constructor = install_constructor(vm, global, NativeFn::String, prototype);
    install_function(vm, constructor, NativeFn::StringFromCharCode);
    install_function(vm, constructor, NativeFn::StringFromCodePoint);
    install_function(vm, constructor, NativeFn::StringRaw);
    let name = vm.session.interns.intern_str("templateObject");
    let template_object = vm.new_function_object(FunctionObject::Native(NativeFn::TemplateObject), name, 3);
    vm.session.realm.template_object = template_object;
}

/// `templateObject(cooked, raw, site)`, which tagged templates call: freezes
/// both arrays, hangs `raw` off `cooked` and caches it for the site.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the compiler emits an exact u64"
)]
pub(super) fn template_object(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (JsValue::Ref(cooked), JsValue::Ref(raw), JsValue::Number(site)) = (arg(args, 0), arg(args, 1), arg(args, 2))
    else {
        return Err(vm.internal_error("templateObject takes two arrays and a site"));
    };
    let site = *site as u64;
    if let Some(&cached) = vm.session.realm.template_cache.get(&site) {
        vm.session.heap.inc_ref(cached);
        return Ok(JsValue::Ref(cached));
    }
    vm.session.heap.inc_ref(*cooked);
    vm.session.realm.template_cache.insert(site, *cooked);
    vm.session.heap.inc_ref(*raw);
    let raw_key = key(vm, "raw");
    vm.define_with_flags(*cooked, raw_key, JsValue::Ref(*raw), PropFlags::NONE);
    for id in [*cooked, *raw] {
        if let Some(object) = vm.object_mut(id) {
            object.extensible = false;
            object.frozen_elements = true;
        }
    }
    Ok(arg(args, 0).clone_with_heap(&vm.session.heap))
}

pub(super) fn constructor(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], construct: bool) -> RunResult<JsValue> {
    let string = match args.first() {
        None => JsString::empty(),
        Some(JsValue::Symbol(symbol)) if !construct => {
            JsString::from(vm.key_display(PropertyKey::Symbol(*symbol)).as_str())
        }
        Some(value) => vm.coerce_string(value)?,
    };
    if construct {
        let proto = vm.session.realm.string_prototype;
        Ok(JsValue::Ref(
            vm.new_class_object(proto, ObjectClass::BoxedString(string)),
        ))
    } else {
        vm.alloc_string(string)
    }
}

pub(super) fn from_char_code(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let mut units = Vec::with_capacity(args.len());
    for value in args {
        let n = vm.coerce_number(value)?;
        #[expect(clippy::cast_possible_truncation, reason = "fromCharCode keeps the low 16 bits")]
        units.push(to_uint32(n) as u16);
    }
    vm.alloc_string(JsString::from_units(&units))
}

pub(super) fn from_code_point(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let mut units = Vec::with_capacity(args.len());
    for value in args {
        let n = vm.coerce_number(value)?;
        let code = if n.fract() == 0.0 && (0.0..=1_114_111.0).contains(&n) {
            Some(to_uint32(n))
        } else {
            None
        };
        let Some(code) = code else {
            let shown = vm.inspect_short(value)?;
            return Err(vm.range_error(&format!("Invalid code point {shown}")));
        };
        match char::from_u32(code) {
            Some(c) => units.extend_from_slice(c.encode_utf16(&mut [0; 2])),
            // a lone surrogate stays one unit
            #[expect(clippy::cast_possible_truncation, reason = "surrogates fit in 16 bits")]
            None => units.push(code as u16),
        }
    }
    vm.alloc_string(JsString::from_units(&units))
}

/// `String.raw(strings, ...subs)`: the raw template parts with the
/// substitutions between them.
pub(super) fn raw(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let strings = arg(args, 0);
    if !strings.is_object() {
        return Err(vm.type_error("Cannot convert undefined or null to object"));
    }
    let raw_key = key(vm, "raw");
    let raw_parts = vm.get(strings, raw_key)?;
    let result = raw_join(vm, &raw_parts, &args[1.min(args.len())..]);
    raw_parts.drop_with(&mut vm.session.heap);
    vm.alloc_string(result?)
}

/// Joins `raw[0], subs[0], raw[1], …` for `String.raw`.
fn raw_join(vm: &mut Vm<'_>, raw_parts: &JsValue, subs: &[JsValue]) -> RunResult<JsString> {
    if !raw_parts.is_object() {
        return Err(vm.type_error("Cannot convert undefined or null to object"));
    }
    let length_key = key(vm, "length");
    let length = vm.get(raw_parts, length_key)?;
    let length = vm.coerce_number_owned(length)?;
    let length = if length.is_nan() || length <= 0.0 {
        0
    } else {
        to_usize(length)
    };
    let mut out = Vec::new();
    for index in 0..length {
        vm.tracker().check_time_every(index)?;
        let part = vm.get(raw_parts, PropertyKey::Index(index_u32(index)))?;
        let text = vm.coerce_string(&part);
        part.drop_with(&mut vm.session.heap);
        let part = text?;
        vm.reserve_units(&mut out, part.len())?;
        out.extend(part.units());
        if index + 1 < length
            && let Some(sub) = subs.get(index)
        {
            let sub = vm.coerce_string(sub)?;
            vm.reserve_units(&mut out, sub.len())?;
            out.extend(sub.units());
        }
    }
    Ok(JsString::from_units(&out))
}

/// The string a method was called on (`RequireObjectCoercible` + `ToString`).
fn this_string(vm: &mut Vm<'_>, this: &JsValue, method: &str) -> RunResult<JsString> {
    match this {
        JsValue::Undefined | JsValue::Null | JsValue::Hole => {
            Err(vm.type_error(&format!("String.prototype.{method} called on null or undefined")))
        }
        JsValue::Ref(id) => match vm.object(*id).map(|o| &o.class) {
            Some(ObjectClass::BoxedString(string)) => Ok(string.clone()),
            _ => vm.coerce_string(this),
        },
        other => vm.coerce_string(other),
    }
}

fn string_result(vm: &mut Vm<'_>, string: JsString) -> RunResult<JsValue> {
    vm.alloc_string(string)
}

pub(super) fn char_at(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "charAt")?;
    let index = integer_arg(vm, args, 0, 0.0)?;
    let unit = (index >= 0.0).then(|| string.unit_at(to_usize(index))).flatten();
    string_result(vm, unit.map_or_else(JsString::empty, |u| JsString::from_units(&[u])))
}

pub(super) fn char_code_at(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "charCodeAt")?;
    let index = integer_arg(vm, args, 0, 0.0)?;
    let unit = (index >= 0.0).then(|| string.unit_at(to_usize(index))).flatten();
    Ok(JsValue::Number(unit.map_or(f64::NAN, f64::from)))
}

pub(super) fn code_point_at(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "codePointAt")?;
    let index = integer_arg(vm, args, 0, 0.0)?;
    if index < 0.0 {
        return Ok(JsValue::Undefined);
    }
    let index = to_usize(index);
    Ok(match string.unit_at(index) {
        None => JsValue::Undefined,
        Some(high) if (0xD800..0xDC00).contains(&high) => match string.unit_at(index + 1) {
            Some(low) if (0xDC00..0xE000).contains(&low) => JsValue::Number(f64::from(
                0x10000 + ((u32::from(high) - 0xD800) << 10) + (u32::from(low) - 0xDC00),
            )),
            _ => JsValue::Number(f64::from(high)),
        },
        Some(unit) => JsValue::Number(f64::from(unit)),
    })
}

/// The first index at or after `from` where `needle` occurs, in linear time.
fn find_units(haystack: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return (from <= haystack.len()).then_some(from);
    }
    if needle.len() > haystack.len() || from > haystack.len() - needle.len() {
        return None;
    }
    kmp_find(haystack[from..].iter().copied(), needle).map(|i| i + from)
}

/// The last index at or before `from` where `needle` occurs, in linear time.
fn rfind_units(haystack: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.len() > haystack.len() {
        return None;
    }
    let end = (haystack.len() - needle.len()).min(from) + needle.len();
    let reversed: Vec<u16> = needle.iter().rev().copied().collect();
    kmp_find(haystack[..end].iter().rev().copied(), &reversed).map(|i| end - i - needle.len())
}

/// Knuth–Morris–Pratt: the offset of `needle`'s first occurrence in `haystack`.
fn kmp_find(haystack: impl Iterator<Item = u16>, needle: &[u16]) -> Option<usize> {
    // failure[i]: the length of the longest proper border of needle[..=i]
    let mut failure = vec![0usize; needle.len()];
    let mut border = 0;
    for i in 1..needle.len() {
        while border > 0 && needle[i] != needle[border] {
            border = failure[border - 1];
        }
        if needle[i] == needle[border] {
            border += 1;
        }
        failure[i] = border;
    }
    let mut matched = 0;
    for (i, unit) in haystack.enumerate() {
        while matched > 0 && unit != needle[matched] {
            matched = failure[matched - 1];
        }
        if unit == needle[matched] {
            matched += 1;
            if matched == needle.len() {
                return Some(i + 1 - needle.len());
            }
        }
    }
    None
}

pub(super) fn index_of(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "indexOf")?;
    let needle = vm.coerce_string(arg(args, 0))?;
    let from = to_usize(integer_arg(vm, args, 1, 0.0)?.min(string.len() as f64));
    let found = find_units(&string.to_units(), &needle.to_units(), from);
    Ok(JsValue::Number(found.map_or(-1.0, |i| i as f64)))
}

pub(super) fn last_index_of(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "lastIndexOf")?;
    let needle = vm.coerce_string(arg(args, 0))?;
    let position = match args.get(1) {
        None | Some(JsValue::Undefined) => f64::INFINITY,
        Some(value) => {
            let n = vm.coerce_number(value)?;
            if n.is_nan() { f64::INFINITY } else { n.trunc() }
        }
    };
    let from = to_usize(position.min(string.len() as f64));
    let found = rfind_units(&string.to_units(), &needle.to_units(), from);
    Ok(JsValue::Number(found.map_or(-1.0, |i| i as f64)))
}

pub(super) fn includes(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "includes")?;
    let needle = vm.coerce_string(arg(args, 0))?;
    let from = to_usize(integer_arg(vm, args, 1, 0.0)?.min(string.len() as f64));
    Ok(JsValue::Bool(
        find_units(&string.to_units(), &needle.to_units(), from).is_some(),
    ))
}

pub(super) fn starts_with(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "startsWith")?;
    let needle = vm.coerce_string(arg(args, 0))?.to_units();
    let from = to_usize(integer_arg(vm, args, 1, 0.0)?.min(string.len() as f64));
    let units = string.to_units();
    Ok(JsValue::Bool(units.get(from..from + needle.len()) == Some(&needle[..])))
}

pub(super) fn ends_with(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "endsWith")?;
    let needle = vm.coerce_string(arg(args, 0))?.to_units();
    let end = to_usize(integer_arg(vm, args, 1, string.len() as f64)?.min(string.len() as f64));
    let units = string.to_units();
    Ok(JsValue::Bool(
        end >= needle.len() && units[end - needle.len()..end] == needle[..],
    ))
}

pub(super) fn slice(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "slice")?;
    let length = string.len();
    let start = super::relative_index(integer_arg(vm, args, 0, 0.0)?, length);
    let end = super::relative_index(integer_arg(vm, args, 1, length as f64)?, length);
    string_result(vm, string.slice(start, end.max(start)))
}

pub(super) fn substring(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "substring")?;
    let length = string.len() as f64;
    let start = to_usize(integer_arg(vm, args, 0, 0.0)?.min(length));
    let end = to_usize(integer_arg(vm, args, 1, length)?.min(length));
    string_result(vm, string.slice(start.min(end), start.max(end)))
}

/// `substr(start, length)`: the legacy form of `slice` taking a length.
pub(super) fn substr(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "substr")?;
    let size = string.len() as f64;
    let start = integer_arg(vm, args, 0, 0.0)?;
    let start = if start < 0.0 {
        (size + start).max(0.0)
    } else {
        start.min(size)
    };
    let length = integer_arg(vm, args, 1, size)?.clamp(0.0, size);
    let end = (start + length).min(size);
    if start >= end {
        return string_result(vm, JsString::empty());
    }
    string_result(vm, string.slice(to_usize(start), to_usize(end)))
}

pub(super) fn to_upper_case(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "toUpperCase")?;
    let mapped = map_case(&string, str::to_uppercase);
    string_result(vm, mapped)
}

pub(super) fn to_lower_case(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "toLowerCase")?;
    let mapped = map_case(&string, str::to_lowercase);
    string_result(vm, mapped)
}

/// Maps the case of each run of valid text (so final sigma sees its context),
/// keeping lone surrogates as they are.
fn map_case(string: &JsString, map: impl Fn(&str) -> String) -> JsString {
    let mut units = Vec::with_capacity(string.len());
    let mut run = String::new();
    for decoded in char::decode_utf16(string.units()) {
        match decoded {
            Ok(c) => run.push(c),
            Err(lone) => {
                units.extend(map(&run).encode_utf16());
                run.clear();
                units.push(lone.unpaired_surrogate());
            }
        }
    }
    units.extend(map(&run).encode_utf16());
    JsString::from_units(&units)
}

/// Trims JavaScript whitespace from the chosen ends.
fn trim_units(string: &JsString, start: bool, end: bool) -> JsString {
    let units = string.to_units();
    let is_space = |unit: &u16| char::from_u32(u32::from(*unit)).is_some_and(is_js_whitespace);
    let mut from = 0;
    let mut to = units.len();
    if start {
        while from < to && is_space(&units[from]) {
            from += 1;
        }
    }
    if end {
        while to > from && is_space(&units[to - 1]) {
            to -= 1;
        }
    }
    JsString::from_units(&units[from..to])
}

pub(super) fn trim(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "trim")?;
    string_result(vm, trim_units(&string, true, true))
}

pub(super) fn trim_start(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "trimStart")?;
    string_result(vm, trim_units(&string, true, false))
}

pub(super) fn trim_end(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "trimEnd")?;
    string_result(vm, trim_units(&string, false, true))
}

pub(super) fn split(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "split")?;
    let separator = arg(args, 0);
    if let Some(method) = protocol_method(vm, separator, WellKnownSymbol::Split)? {
        let limit = arg(args, 1).clone_with_heap(&vm.session.heap);
        return call_protocol(vm, method, separator, string, vec![limit]);
    }
    let limit = match args.get(1) {
        None | Some(JsValue::Undefined) => usize::MAX,
        Some(value) => {
            let n = vm.coerce_number(value)?;
            to_uint32(n) as usize
        }
    };
    let mut parts = Vec::new();
    if limit == 0 {
        return vm.new_array(parts);
    }
    let separator = match separator {
        JsValue::Undefined => {
            parts.push(vm.alloc_string(string)?);
            return vm.new_array(parts);
        }
        other => vm.coerce_string(other)?.to_units(),
    };
    let units = string.to_units();
    if separator.is_empty() {
        for unit in units.iter().take(limit) {
            parts.push(vm.alloc_string(JsString::from_units(&[*unit]))?);
        }
        return vm.new_array(parts);
    }
    let mut start = 0;
    while let Some(found) = find_units(&units, &separator, start) {
        if parts.len() >= limit {
            break;
        }
        parts.push(vm.alloc_string(JsString::from_units(&units[start..found]))?);
        start = found + separator.len();
        vm.tracker().check_memory_time_every(parts.len())?;
    }
    if parts.len() < limit {
        parts.push(vm.alloc_string(JsString::from_units(&units[start..]))?);
    }
    vm.new_array(parts)
}

pub(super) fn repeat(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "repeat")?;
    let count = integer_arg(vm, args, 0, 0.0)?;
    if count < 0.0 || count.is_infinite() {
        let shown = number_to_string(count);
        return Err(vm.range_error(&format!("Invalid count value: {shown}")));
    }
    let count = to_usize(count);
    let len = string.len().saturating_mul(count);
    vm.check_string_length(len)?;
    vm.tracker().check_allocation(len.saturating_mul(2))?;
    let units = string.to_units();
    let mut out = Vec::with_capacity(len);
    for _ in 0..count {
        out.extend_from_slice(&units);
    }
    string_result(vm, JsString::from_units(&out))
}

/// `padStart` / `padEnd`.
fn pad(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], at_start: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, if at_start { "padStart" } else { "padEnd" })?;
    let target = to_usize(integer_arg(vm, args, 0, 0.0)?);
    let filler = match arg(args, 1) {
        JsValue::Undefined => vec![u16::from(b' ')],
        other => vm.coerce_string(other)?.to_units(),
    };
    if target <= string.len() || filler.is_empty() {
        return string_result(vm, string);
    }
    vm.check_string_length(target)?;
    vm.tracker().check_allocation(target * 2)?;
    let missing = target - string.len();
    let padding: Vec<u16> = filler.iter().copied().cycle().take(missing).collect();
    let units = string.to_units();
    let mut out = Vec::with_capacity(target);
    if at_start {
        out.extend(padding);
        out.extend(units);
    } else {
        out.extend(units);
        out.extend(padding);
    }
    string_result(vm, JsString::from_units(&out))
}

pub(super) fn pad_start(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    pad(vm, this, args, true)
}

pub(super) fn pad_end(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    pad(vm, this, args, false)
}

/// `replace` / `replaceAll`: a pattern with a `Symbol.replace` method (a
/// regexp) handles itself; otherwise a string pattern is matched literally
/// with a string or function replacement.
fn replace_impl(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], all: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, if all { "replaceAll" } else { "replace" })?;
    let pattern_value = arg(args, 0);
    let replacement = arg(args, 1);
    if !pattern_value.is_nullish() {
        if all && is_regexp(vm, pattern_value)? && !flags_include(vm, pattern_value, b'g', "replaceAll")? {
            return Err(vm.type_error("String.prototype.replaceAll called with a non-global RegExp argument"));
        }
        if let Some(method) = protocol_method(vm, pattern_value, WellKnownSymbol::Replace)? {
            let replacement = replacement.clone_with_heap(&vm.session.heap);
            return call_protocol(vm, method, pattern_value, string, vec![replacement]);
        }
    }
    let pattern = vm.coerce_string(pattern_value)?.to_units();
    let template = if vm.is_callable(replacement) {
        None
    } else {
        Some(vm.coerce_string(replacement)?.to_units())
    };
    let units = string.to_units();
    let mut out: Vec<u16> = Vec::with_capacity(units.len());
    let mut start = 0;
    let mut last_end = 0;
    while let Some(found) = find_units(&units, &pattern, start) {
        vm.reserve_units(&mut out, found - last_end)?;
        out.extend_from_slice(&units[last_end..found]);
        if let Some(template) = &template {
            let context = MatchContext {
                subject: &units,
                position: found,
                matched: &pattern,
                captures: &[],
                groups: None,
            };
            get_substitution(vm, template, &context, &mut out)?;
        } else {
            let matched_value = vm.alloc_string(JsString::from_units(&pattern))?;
            let whole = vm.alloc_string(string.clone())?;
            let result = vm.call(
                replacement.clone_with_heap(&vm.session.heap),
                JsValue::Undefined,
                vec![matched_value, JsValue::Number(found as f64), whole],
            )?;
            let text = vm.coerce_string(&result);
            result.drop_with(&mut vm.session.heap);
            let text = text?;
            vm.reserve_units(&mut out, text.len())?;
            out.extend(text.units());
        }
        last_end = found + pattern.len();
        start = if pattern.is_empty() { found + 1 } else { last_end };
        if !all || start > units.len() {
            break;
        }
    }
    if last_end <= units.len() {
        out.extend_from_slice(&units[last_end..]);
    }
    string_result(vm, JsString::from_units(&out))
}

/// The pieces `GetSubstitution` expands a replacement template against.
pub(super) struct MatchContext<'a> {
    pub subject: &'a [u16],
    /// Where the match starts in `subject`.
    pub position: usize,
    pub matched: &'a [u16],
    /// Captures 1..n; `None` for a group that did not participate.
    pub captures: &'a [Option<JsString>],
    /// The named-groups object, when the pattern has named groups.
    pub groups: Option<&'a JsValue>,
}

/// `GetSubstitution`: expands `$$`, `$&`, `` $` ``, `$'`, `$n`, `$nn` and
/// `$<name>` in `template` into `out`; anything else stays literal.
pub(super) fn get_substitution(
    vm: &mut Vm<'_>,
    template: &[u16],
    context: &MatchContext<'_>,
    out: &mut Vec<u16>,
) -> RunResult<()> {
    let dollar = u16::from(b'$');
    let digit = |unit: u16| {
        (u16::from(b'0')..=u16::from(b'9'))
            .contains(&unit)
            .then(|| usize::from(unit - u16::from(b'0')))
    };
    let group_count = context.captures.len();
    let mut i = 0;
    while i < template.len() {
        let unit = template[i];
        if unit != dollar || i + 1 >= template.len() {
            out.push(unit);
            i += 1;
            continue;
        }
        let next = template[i + 1];
        i += 2;
        let literal = |out: &mut Vec<u16>| {
            out.push(dollar);
            out.push(next);
        };
        if next == dollar {
            out.push(dollar);
        } else if next == u16::from(b'&') {
            vm.reserve_units(out, context.matched.len())?;
            out.extend_from_slice(context.matched);
        } else if next == u16::from(b'`') {
            vm.reserve_units(out, context.position)?;
            out.extend_from_slice(&context.subject[..context.position]);
        } else if next == u16::from(b'\'') {
            let after = (context.position + context.matched.len()).min(context.subject.len());
            vm.reserve_units(out, context.subject.len() - after)?;
            out.extend_from_slice(&context.subject[after..]);
        } else if let Some(first) = digit(next) {
            // a capture is a slice of the subject
            vm.reserve_units(out, context.subject.len())?;
            // `$nn` when that group exists, else `$n` and the second digit stays literal
            let two_digit = template
                .get(i)
                .and_then(|unit| digit(*unit))
                .map(|second| first * 10 + second)
                .filter(|n| (1..=group_count).contains(n));
            if let Some(n) = two_digit {
                push_capture(context, n, out);
                i += 1;
            } else if (1..=group_count).contains(&first) {
                push_capture(context, first, out);
            } else {
                literal(out);
            }
        } else if next == u16::from(b'<') {
            let close = context
                .groups
                .and_then(|_| template[i..].iter().position(|unit| *unit == u16::from(b'>')));
            match (context.groups, close) {
                (Some(groups), Some(close)) => {
                    let name = JsString::from_units(&template[i..i + close]);
                    i += close + 1;
                    let name_value = vm.alloc_string(name)?;
                    let key = vm.coerce_key(name_value)?;
                    let value = vm.get(groups, key)?;
                    if value != JsValue::Undefined {
                        let text = vm.coerce_string(&value);
                        value.drop_with(&mut vm.session.heap);
                        out.extend(text?.units());
                    }
                }
                _ => literal(out),
            }
        } else {
            literal(out);
        }
    }
    Ok(())
}

/// Appends capture `n` (1-based) when it participated.
fn push_capture(context: &MatchContext<'_>, n: usize, out: &mut Vec<u16>) {
    if let Some(Some(capture)) = context.captures.get(n - 1) {
        out.extend(capture.units());
    }
}

/// `GetMethod(value, symbol)` for an object argument: the protocol method a
/// regexp-like value supplies, `None` for a primitive or an absent method.
fn protocol_method(vm: &mut Vm<'_>, value: &JsValue, symbol: WellKnownSymbol) -> RunResult<Option<JsValue>> {
    if !value.is_object() {
        return Ok(None);
    }
    let method = vm.get(value, PropertyKey::Symbol(symbol.id()))?;
    if method.is_nullish() {
        method.drop_with(&mut vm.session.heap);
        Ok(None)
    } else if vm.is_callable(&method) {
        Ok(Some(method))
    } else {
        let shown = vm.inspect_short(&method);
        method.drop_with(&mut vm.session.heap);
        let receiver = vm.inspect_short(value)?;
        let key = vm.key_display(PropertyKey::Symbol(symbol.id()));
        Err(vm.type_error(&format!(
            "'{}' returned for property '{key}' of object '{receiver}' is not a function",
            shown?
        )))
    }
}

/// Calls a protocol method as `receiver[symbol](string, …extra)`, consuming `method` and `extra`.
fn call_protocol(
    vm: &mut Vm<'_>,
    method: JsValue,
    receiver: &JsValue,
    string: JsString,
    extra: Vec<JsValue>,
) -> RunResult<JsValue> {
    let string = match vm.alloc_string(string) {
        Ok(string) => string,
        Err(err) => {
            vm.drop_all(method, extra);
            return Err(err);
        }
    };
    let mut call_args = vec![string];
    call_args.extend(extra);
    vm.call(method, receiver.clone_with_heap(&vm.session.heap), call_args)
}

/// `IsRegExp`: an object whose `Symbol.match` is truthy, or a `RegExp` without one.
fn is_regexp(vm: &mut Vm<'_>, value: &JsValue) -> RunResult<bool> {
    let JsValue::Ref(id) = value else {
        return Ok(false);
    };
    let matcher = vm.get(value, PropertyKey::Symbol(WellKnownSymbol::Match.id()))?;
    let result = if matcher == JsValue::Undefined {
        matches!(vm.object(*id).map(|o| &o.class), Some(ObjectClass::RegExp(_)))
    } else {
        vm.to_boolean(&matcher)
    };
    matcher.drop_with(&mut vm.session.heap);
    Ok(result)
}

/// Whether `ToString(Get(regexp, "flags"))` contains `flag`.
fn flags_include(vm: &mut Vm<'_>, regexp: &JsValue, flag: u8, method: &str) -> RunResult<bool> {
    let key = key(vm, "flags");
    let flags = vm.get(regexp, key)?;
    if flags.is_nullish() {
        flags.drop_with(&mut vm.session.heap);
        return Err(vm.type_error(&format!(
            "The .flags property of the argument to String.prototype.{method} cannot be null or undefined"
        )));
    }
    let text = vm.coerce_string(&flags);
    flags.drop_with(&mut vm.session.heap);
    Ok(text?.units().any(|unit| unit == u16::from(flag)))
}

pub(super) fn match_(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "match")?;
    regexp_dispatch(
        vm,
        string,
        arg(args, 0),
        WellKnownSymbol::Match,
        None,
        regexp::symbol_match,
    )
}

pub(super) fn search(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "search")?;
    regexp_dispatch(
        vm,
        string,
        arg(args, 0),
        WellKnownSymbol::Search,
        None,
        regexp::symbol_search,
    )
}

pub(super) fn match_all(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "matchAll")?;
    let regexp_value = arg(args, 0);
    if !regexp_value.is_nullish() && is_regexp(vm, regexp_value)? && !flags_include(vm, regexp_value, b'g', "matchAll")?
    {
        return Err(vm.type_error("String.prototype.matchAll called with a non-global RegExp argument"));
    }
    regexp_dispatch(
        vm,
        string,
        regexp_value,
        WellKnownSymbol::MatchAll,
        Some("g"),
        regexp::symbol_match_all,
    )
}

/// `match` / `matchAll` / `search`: the argument's protocol method when it
/// has one, else `fallback` on a `RegExp` built from the argument (so
/// `undefined` matches everything).
fn regexp_dispatch(
    vm: &mut Vm<'_>,
    string: JsString,
    regexp_value: &JsValue,
    symbol: WellKnownSymbol,
    flags: Option<&str>,
    fallback: NativeImpl,
) -> RunResult<JsValue> {
    if !regexp_value.is_nullish()
        && let Some(method) = protocol_method(vm, regexp_value, symbol)?
    {
        return call_protocol(vm, method, regexp_value, string, Vec::new());
    }
    let flags = flags.map_or(JsValue::Undefined, |flags| vm.atom_value(flags));
    let ctor_args = [regexp_value.clone_with_heap(&vm.session.heap), flags];
    let rx = regexp::constructor(vm, &JsValue::Undefined, &ctor_args, true);
    for value in ctor_args {
        value.drop_with(&mut vm.session.heap);
    }
    let rx = rx?;
    let string = match vm.alloc_string(string) {
        Ok(string) => string,
        Err(err) => {
            rx.drop_with(&mut vm.session.heap);
            return Err(err);
        }
    };
    let result = fallback(vm, &rx, slice::from_ref(&string), false);
    vm.drop_all(rx, vec![string]);
    result
}

pub(super) fn replace(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    replace_impl(vm, this, args, false)
}

pub(super) fn replace_all(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    replace_impl(vm, this, args, true)
}

/// `normalize(form)` through the vendored Unicode 17 tables; `form` defaults to NFC.
pub(super) fn normalize(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "normalize")?;
    let form = match arg(args, 0) {
        JsValue::Undefined => NormalizationForm::Nfc,
        other => match vm.coerce_string(other)?.to_string_lossy().as_str() {
            "NFC" => NormalizationForm::Nfc,
            "NFD" => NormalizationForm::Nfd,
            "NFKC" => NormalizationForm::Nfkc,
            "NFKD" => NormalizationForm::Nfkd,
            _ => {
                return Err(vm.range_error("The normalization form should be one of NFC, NFD, NFKC, NFKD."));
            }
        },
    };
    // a decomposition can grow the string several times over
    // NFKD expands a code point to at most 18
    vm.tracker().check_allocation(string.len().saturating_mul(18 * 2))?;
    let normalized = match &string {
        JsString::Latin1(bytes) => unicode::normalize::normalize(bytes.as_slice(), form),
        JsString::Utf16(units) => unicode::normalize::normalize(units.as_slice(), form),
    };
    match normalized {
        Ok(buffer) => string_result(vm, JsString::from_units(&buffer.to_utf16())),
        Err(_) => Err(vm.range_error("Invalid string length")),
    }
}

pub(super) fn at(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "at")?;
    let length = string.len() as f64;
    let index = integer_arg(vm, args, 0, 0.0)?;
    let index = if index < 0.0 { length + index } else { index };
    if index < 0.0 || index >= length {
        return Ok(JsValue::Undefined);
    }
    let unit = string.unit_at(to_usize(index)).expect("in range");
    string_result(vm, JsString::from_units(&[unit]))
}

pub(super) fn concat(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "concat")?;
    let mut parts = vec![vm.alloc_string(string)?];
    parts.extend(args.iter().map(|a| a.clone_with_heap(&vm.session.heap)));
    vm.concat_strings(parts)
}

pub(super) fn to_string(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    match this {
        JsValue::Atom(_) | JsValue::Str(_) => Ok(this.clone_with_heap(&vm.session.heap)),
        JsValue::Ref(id) => match vm.object(*id).map(|o| &o.class) {
            Some(ObjectClass::BoxedString(string)) => {
                let string = string.clone();
                vm.alloc_string(string)
            }
            _ => Err(vm.type_error("String.prototype.toString requires that 'this' be a String")),
        },
        _ => Err(vm.type_error("String.prototype.toString requires that 'this' be a String")),
    }
}

/// `localeCompare` without locales: code-unit order.
pub(super) fn locale_compare(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "localeCompare")?;
    let other = vm.coerce_string(arg(args, 0))?;
    Ok(JsValue::Number(match string.cmp(&other) {
        Ordering::Less => -1.0,
        Ordering::Equal => 0.0,
        Ordering::Greater => 1.0,
    }))
}

pub(super) fn iterator(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let string = this_string(vm, this, "[Symbol.iterator]")?;
    let value = vm.alloc_string(string)?;
    vm.get_iterator(value)
}
