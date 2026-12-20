//! `JSON.stringify` and `JSON.parse`.

use std::{fmt::Write, slice};

use super::{NativeFn, arg, install_function, install_value, plain_object};
use crate::{
    error::{RunResult, Throw},
    heap::{HeapId, ObjectClass, PropFlags, PropertyKey, Slot},
    intern::StaticAtom,
    string::JsString,
    value::JsValue,
    vm::{
        Vm,
        number::{index_u32, number_to_string, to_usize},
    },
};

pub(super) fn install(vm: &mut Vm<'_>, global: HeapId) {
    let json = plain_object(vm);
    install_function(vm, json, NativeFn::JsonStringify);
    install_function(vm, json, NativeFn::JsonParse);
    install_value(vm, global, "JSON", JsValue::Ref(json), PropFlags::HIDDEN);
}

pub(super) fn stringify(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let indent = match arg(args, 2) {
        JsValue::Number(n) => " ".repeat(to_usize(n.clamp(0.0, 10.0))),
        value @ (JsValue::Atom(_) | JsValue::Str(_)) => {
            let text = vm.string_of(value).expect("string").to_string_lossy();
            text.chars().take(10).collect()
        }
        _ => String::new(),
    };
    let replacer = arg(args, 1);
    let allow = if vm.is_array(replacer) {
        Some(property_list(vm, replacer)?)
    } else {
        None
    };
    let replacer = if vm.is_callable(replacer) { Some(replacer) } else { None };
    let mut serializer = Serializer {
        indent,
        replacer,
        allow,
        stack: Vec::new(),
        out: String::new(),
        visited: 0,
    };
    let holder = vm.new_object();
    let JsValue::Ref(holder_id) = &holder else {
        unreachable!()
    };
    let key = vm.atom_value("");
    let value = arg(args, 0).clone_with_heap(&vm.session.heap);
    vm.define_data(*holder_id, PropertyKey::Atom(StaticAtom::Empty.id()), value);
    let written = serializer.value(vm, &holder, key, 0);
    holder.drop_with(&mut vm.session.heap);
    if written? {
        let text = serializer.out;
        vm.alloc_string(JsString::from(text.as_str()))
    } else {
        Ok(JsValue::Undefined)
    }
}

/// An array replacer's names: its strings and numbers (boxed or not), once each.
fn property_list(vm: &mut Vm<'_>, replacer: &JsValue) -> RunResult<Vec<PropertyKey>> {
    let items = vm.array_to_vec(replacer.clone_with_heap(&vm.session.heap))?;
    let mut keys = Vec::new();
    let mut outcome = Ok(());
    for item in items {
        let named = match &item {
            JsValue::Atom(_) | JsValue::Str(_) | JsValue::Number(_) => true,
            JsValue::Ref(id) => matches!(
                vm.object(*id).map(|o| &o.class),
                Some(ObjectClass::BoxedString(_) | ObjectClass::BoxedNumber(_))
            ),
            _ => false,
        };
        if !named || outcome.is_err() {
            item.drop_with(&mut vm.session.heap);
            continue;
        }
        match vm.coerce_string(&item) {
            Ok(name) => {
                item.drop_with(&mut vm.session.heap);
                match vm.alloc_string(name).and_then(|name| vm.coerce_key(name)) {
                    Ok(key) if !keys.contains(&key) => keys.push(key),
                    Ok(_) => {}
                    Err(err) => outcome = Err(err),
                }
            }
            Err(err) => {
                item.drop_with(&mut vm.session.heap);
                outcome = Err(err);
            }
        }
    }
    outcome.map(|()| keys)
}

/// `JSON.stringify(value)` as Rust text, `None` for `undefined`.
pub(crate) fn stringify_to_string(vm: &mut Vm<'_>, value: &JsValue) -> RunResult<Option<String>> {
    let result = stringify(vm, &JsValue::Undefined, slice::from_ref(value), false)?;
    let text = vm.string_of(&result).map(|s| s.to_string_lossy());
    result.drop_with(&mut vm.session.heap);
    Ok(text)
}

/// The serializer state: output buffer, indentation, and the objects on the
/// current path (for the circular-structure error).
struct Serializer<'a> {
    indent: String,
    replacer: Option<&'a JsValue>,
    /// An array replacer's property names, which replace each object's own keys.
    allow: Option<Vec<PropertyKey>>,
    /// The objects being serialized and the key each was reached through.
    stack: Vec<(HeapId, String)>,
    out: String,
    /// Properties visited, for the amortized resource check.
    visited: usize,
}

impl Serializer<'_> {
    /// Preflights, then reserves, `additional` more bytes of output.
    fn reserve(&mut self, vm: &mut Vm<'_>, additional: usize) -> RunResult<()> {
        let len = self.out.len().saturating_add(additional);
        vm.check_string_length(len)?;
        if len > self.out.capacity() {
            let capacity = len.max(self.out.capacity().saturating_mul(2));
            vm.tracker().check_pending_allocation(capacity)?;
            self.out.reserve(additional);
        }
        Ok(())
    }

    /// `SerializeJSONProperty`: writes `holder[key]`, returning whether anything was written.
    fn value(&mut self, vm: &mut Vm<'_>, holder: &JsValue, key: JsValue, depth: usize) -> RunResult<bool> {
        // each nesting level recurses here, so the recursion limit applies to the structure too
        if depth > MAX_JSON_DEPTH {
            key.drop_with(&mut vm.session.heap);
            return Err(vm.range_error("Maximum call stack size exceeded"));
        }
        self.visited += 1;
        if let Err(err) = vm.tracker().check_memory_time_every(self.visited) {
            key.drop_with(&mut vm.session.heap);
            return Err(err.into());
        }
        let resolved = self.resolve(vm, holder, &key);
        key.drop_with(&mut vm.session.heap);
        let (key_name, mut value) = resolved?;
        // unwrap boxed primitives
        if let JsValue::Ref(id) = &value {
            let unboxed = match vm.object(*id).map(|o| &o.class) {
                Some(ObjectClass::BoxedNumber(n)) => Some(JsValue::Number(*n)),
                Some(ObjectClass::BoxedBool(b)) => Some(JsValue::Bool(*b)),
                Some(ObjectClass::BoxedString(s)) => {
                    let s = s.clone();
                    Some(vm.alloc_string(s)?)
                }
                _ => None,
            };
            if let Some(unboxed) = unboxed {
                value.drop_with(&mut vm.session.heap);
                value = unboxed;
            }
        }
        let written = match &value {
            JsValue::Null => {
                self.out.push_str("null");
                true
            }
            JsValue::Bool(b) => {
                self.out.push_str(if *b { "true" } else { "false" });
                true
            }
            JsValue::Number(n) => {
                if n.is_finite() {
                    self.out.push_str(&number_to_string(*n));
                } else {
                    self.out.push_str("null");
                }
                true
            }
            JsValue::Atom(_) | JsValue::Str(_) => {
                let text = vm.string_of(&value).expect("string");
                self.reserve(vm, quoted_len(text.units()))?;
                quote_json(text.units(), &mut self.out);
                true
            }
            JsValue::Ref(id) if !vm.is_callable_id(*id) => {
                let id = *id;
                let key_text = key_display(&key_name);
                if let Some(start) = self.stack.iter().position(|(seen, _)| *seen == id) {
                    let message = self.circular_message(vm, start, &key_text);
                    value.drop_with(&mut vm.session.heap);
                    return Err(vm.type_error(&message));
                }
                self.stack.push((id, key_text));
                let result = if vm.is_array(&JsValue::Ref(vm.proxy_target_deep(id))) {
                    self.array(vm, &value, id, depth)
                } else {
                    self.object(vm, &value, id, depth)
                };
                self.stack.pop();
                if let Err(err) = result {
                    value.drop_with(&mut vm.session.heap);
                    return Err(err);
                }
                true
            }
            _ => false,
        };
        value.drop_with(&mut vm.session.heap);
        vm.tracker().check_growth(self.out.len(), self.out.capacity(), 1)?;
        Ok(written)
    }

    /// `holder[key]` after `toJSON` and the replacer, with the key's display name.
    fn resolve(&self, vm: &mut Vm<'_>, holder: &JsValue, key: &JsValue) -> RunResult<(String, JsValue)> {
        let property_key = vm.coerce_key(key.clone_with_heap(&vm.session.heap))?;
        let key_name = vm.key_display(property_key);
        let mut value = vm.get(holder, property_key)?;
        if value.is_object() {
            let to_json_name = vm.session.interns.intern_str("toJSON");
            let to_json = match vm.get_atom(&value, to_json_name) {
                Ok(to_json) => to_json,
                Err(err) => {
                    value.drop_with(&mut vm.session.heap);
                    return Err(err);
                }
            };
            if vm.is_callable(&to_json) {
                let key_value = key_argument(vm, key)?;
                value = vm.call(to_json, value, vec![key_value])?;
            } else {
                to_json.drop_with(&mut vm.session.heap);
            }
        }
        if let Some(replacer) = self.replacer {
            let key_value = match key_argument(vm, key) {
                Ok(key_value) => key_value,
                Err(err) => {
                    value.drop_with(&mut vm.session.heap);
                    return Err(err);
                }
            };
            value = vm.call(
                replacer.clone_with_heap(&vm.session.heap),
                holder.clone_with_heap(&vm.session.heap),
                vec![key_value, value],
            )?;
        }
        Ok((key_name, value))
    }

    /// V8's description of the cycle: where it starts, the path down, and
    /// the property that closes it.
    fn circular_message(&self, vm: &mut Vm<'_>, start: usize, closing: &str) -> String {
        let mut message = format!(
            "Converting circular structure to JSON\n    --> starting at object with constructor '{}'",
            constructor_name(vm, self.stack[start].0)
        );
        for (id, key) in &self.stack[start + 1..] {
            let constructor = constructor_name(vm, *id);
            let _ = write!(message, "\n    |     {key} -> object with constructor '{constructor}'");
        }
        let _ = write!(message, "\n    --- {closing} closes the circle");
        message
    }

    fn newline(&mut self, depth: usize) {
        if !self.indent.is_empty() {
            self.out.push('\n');
            for _ in 0..depth {
                self.out.push_str(&self.indent);
            }
        }
    }

    fn array(&mut self, vm: &mut Vm<'_>, array: &JsValue, id: HeapId, depth: usize) -> RunResult<()> {
        let length = if vm.is_proxy(id) {
            let length = vm.get_atom(array, StaticAtom::Length.id())?;
            to_usize(vm.coerce_number_owned(length)?)
        } else {
            vm.object(id).map_or(0, |o| o.elements.len())
        };
        if length == 0 {
            self.out.push_str("[]");
            return Ok(());
        }
        self.out.push('[');
        for index in 0..length {
            if index > 0 {
                self.out.push(',');
            }
            self.newline(depth + 1);
            if !self.value(vm, array, JsValue::Number(index as f64), depth + 1)? {
                self.out.push_str("null");
            }
        }
        self.newline(depth);
        self.out.push(']');
        Ok(())
    }

    fn object(&mut self, vm: &mut Vm<'_>, object: &JsValue, id: HeapId, depth: usize) -> RunResult<()> {
        let keys = match &self.allow {
            Some(allow) => allow.clone(),
            None => vm.own_keys_checked(id, true)?,
        };
        self.out.push('{');
        let mut first = true;
        for key in keys {
            if let Some(Slot::Accessor { getter, .. }) = vm.object(id).and_then(|o| o.props.get(&key))
                && getter.is_nullish()
            {
                continue;
            }
            let mark = self.out.len();
            if !first {
                self.out.push(',');
            }
            self.newline(depth + 1);
            let name = vm.key_display(key);
            self.reserve(vm, quoted_len(name.encode_utf16()))?;
            quote_json(name.encode_utf16(), &mut self.out);
            self.out.push(':');
            if !self.indent.is_empty() {
                self.out.push(' ');
            }
            let key_value = vm.key_to_value(key);
            if self.value(vm, object, key_value, depth + 1)? {
                first = false;
            } else {
                self.out.truncate(mark);
            }
        }
        if first {
            self.out.push('}');
        } else {
            self.newline(depth);
            self.out.push('}');
        }
        Ok(())
    }
}

/// The key `toJSON` and a replacer receive: always a string, though array
/// elements are walked with number keys so serializing interns nothing.
fn key_argument(vm: &mut Vm<'_>, key: &JsValue) -> RunResult<JsValue> {
    match key {
        JsValue::Number(n) => vm.alloc_string(JsString::from(number_to_string(*n).as_str())),
        other => Ok(other.clone_with_heap(&vm.session.heap)),
    }
}

/// `property 'name'` or `index N`, as V8 names a step of a cycle.
fn key_display(key: &str) -> String {
    if key.bytes().all(|b| b.is_ascii_digit()) && !key.is_empty() {
        format!("index {key}")
    } else {
        format!("property '{key}'")
    }
}

/// The `constructor.name` of an object, `Object` when it has none.
fn constructor_name(vm: &mut Vm<'_>, id: HeapId) -> String {
    let value = JsValue::Ref(id);
    let constructor = vm
        .get_atom(&value, StaticAtom::Constructor.id())
        .unwrap_or(JsValue::Undefined);
    let name = vm
        .get_atom(&constructor, StaticAtom::Name.id())
        .unwrap_or(JsValue::Undefined);
    constructor.drop_with(&mut vm.session.heap);
    let text = vm.string_of(&name).map(|s| s.to_string_lossy());
    name.drop_with(&mut vm.session.heap);
    text.filter(|t| !t.is_empty()).unwrap_or_else(|| "Object".to_owned())
}

/// Writes a JSON string literal.
/// The length of `quote_json`'s output for `units`, so the output can be preflighted.
fn quoted_len(units: impl Iterator<Item = u16>) -> usize {
    let escaped: usize = char::decode_utf16(units)
        .map(|c| match c {
            Ok('"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}') => 2,
            Ok(c) if (c as u32) < 0x20 => 6,
            Ok(c) => c.len_utf8(),
            Err(_) => 6,
        })
        .sum();
    escaped + 2
}

/// Writes `units` as a JSON string literal; a lone surrogate is escaped, as
/// well-formed `JSON.stringify` requires.
fn quote_json(units: impl Iterator<Item = u16>, out: &mut String) {
    out.push('"');
    for c in char::decode_utf16(units) {
        let c = match c {
            Ok(c) => c,
            Err(err) => {
                let _ = write!(out, "\\u{:04x}", err.unpaired_surrogate());
                continue;
            }
        };
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

pub(super) fn parse(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let text = vm.coerce_string(arg(args, 0))?.to_string_lossy();
    let mut parser = Parser {
        bytes: text.as_bytes(),
        pos: 0,
        text: &text,
    };
    parser.skip_whitespace();
    let value = parser.value(vm, 0)?;
    parser.skip_whitespace();
    if parser.pos < parser.bytes.len() {
        value.drop_with(&mut vm.session.heap);
        return Err(parser.at(vm, "Unexpected non-whitespace character after JSON"));
    }
    let reviver = arg(args, 1);
    if vm.is_callable(reviver) {
        let holder = vm.new_object();
        let JsValue::Ref(holder_id) = &holder else {
            unreachable!()
        };
        vm.define_data(*holder_id, PropertyKey::Atom(StaticAtom::Empty.id()), value);
        let key = JsValue::Atom(StaticAtom::Empty.id());
        let result = revive(vm, reviver, &holder, key);
        holder.drop_with(&mut vm.session.heap);
        return result;
    }
    Ok(value)
}

/// `InternalizeJSONProperty`: applies the reviver bottom-up.
fn revive(vm: &mut Vm<'_>, reviver: &JsValue, holder: &JsValue, key: JsValue) -> RunResult<JsValue> {
    let value = vm
        .coerce_key(key.clone_with_heap(&vm.session.heap))
        .and_then(|property_key| vm.get(holder, property_key));
    let value = match value {
        Ok(value) => value,
        Err(err) => {
            key.drop_with(&mut vm.session.heap);
            return Err(err);
        }
    };
    if let Err(err) = revive_children(vm, reviver, &value) {
        vm.drop_all(key, vec![value]);
        return Err(err);
    }
    vm.call(
        reviver.clone_with_heap(&vm.session.heap),
        holder.clone_with_heap(&vm.session.heap),
        vec![key, value],
    )
}

/// Revives each property of `value` in place, deleting those the reviver maps to `undefined`.
fn revive_children(vm: &mut Vm<'_>, reviver: &JsValue, value: &JsValue) -> RunResult<()> {
    let JsValue::Ref(id) = value else {
        return Ok(());
    };
    let id = *id;
    let keys: Vec<PropertyKey> = if vm.is_array(value) {
        (0..vm.object(id).map_or(0, |o| o.elements.len()))
            .map(|i| PropertyKey::Index(index_u32(i)))
            .collect()
    } else {
        vm.own_keys(id, true)
    };
    for child_key in keys {
        let child_name = vm.key_to_value(child_key);
        let revived = revive(vm, reviver, value, child_name)?;
        if revived == JsValue::Undefined {
            vm.delete(value, child_key)?;
        } else {
            vm.define_data(id, child_key, revived);
        }
    }
    Ok(())
}

/// A recursive-descent JSON reader producing sandbox values.
struct Parser<'t> {
    bytes: &'t [u8],
    pos: usize,
    text: &'t str,
}

/// Nesting beyond this is a `SyntaxError`, protecting the Rust stack.
const MAX_JSON_DEPTH: usize = 512;

impl Parser<'_> {
    fn skip_whitespace(&mut self) {
        while self.pos < self.bytes.len() && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\n' | b'\r') {
            self.pos += 1;
        }
    }

    /// A positioned error, in V8's wording: `… in JSON at position N (line L column C)`.
    fn at(&self, vm: &mut Vm<'_>, message: &str) -> Throw {
        let before = &self.text[..self.pos.min(self.text.len())];
        let line = before.matches('\n').count() + 1;
        let column = before.rfind('\n').map_or(self.pos, |i| self.pos - i - 1) + 1;
        // the trailing-garbage message already says "after JSON"
        let joiner = if message.ends_with("after JSON") {
            ""
        } else {
            " in JSON"
        };
        vm.syntax_error(&format!(
            "{message}{joiner} at position {} (line {line} column {column})",
            self.pos
        ))
    }

    /// The error for a value that starts with the wrong character, or ends early.
    fn unexpected(&self, vm: &mut Vm<'_>) -> Throw {
        let Some(c) = self.text[self.pos.min(self.text.len())..].chars().next() else {
            return vm.syntax_error("Unexpected end of JSON input");
        };
        // a bare word that is not a prefix of a literal names the whole input
        if c.is_ascii_alphabetic() || c == '_' || c == '$' {
            let word: String = self.text[self.pos..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '$')
                .collect();
            if !["true", "false", "null"]
                .iter()
                .any(|literal| literal.starts_with(word.as_str()))
            {
                return vm.syntax_error(&format!("{} is not valid JSON", self.context()));
            }
        }
        vm.syntax_error(&format!("Unexpected token '{c}', {} is not valid JSON", self.context()))
    }

    /// The quoted source V8 shows: the whole text when short, else a window around the position.
    fn context(&self) -> String {
        const MAX_WHOLE: usize = 40;
        const WINDOW: usize = 10;
        let chars: Vec<char> = self.text.chars().collect();
        if chars.len() <= MAX_WHOLE {
            return format!("\"{}\"", self.text);
        }
        let position = self.text[..self.pos.min(self.text.len())].chars().count();
        let start = position.saturating_sub(WINDOW);
        let end = (position + WINDOW).min(chars.len());
        let window: String = chars[start..end].iter().collect();
        let prefix = if start > 0 { "..." } else { "" };
        let suffix = if end < chars.len() { "..." } else { "" };
        format!("{prefix}\"{window}\"{suffix}")
    }

    fn value(&mut self, vm: &mut Vm<'_>, depth: usize) -> RunResult<JsValue> {
        if depth > MAX_JSON_DEPTH {
            return Err(vm.range_error("Maximum call stack size exceeded"));
        }
        vm.tracker().check_memory_time_every(self.pos)?;
        match self.bytes.get(self.pos) {
            Some(b'{') => self.object(vm, depth),
            Some(b'[') => self.array(vm, depth),
            Some(b'"') => {
                let string = self.string(vm)?;
                vm.alloc_string(string)
            }
            Some(b't') => self.literal(vm, "true", JsValue::Bool(true)),
            Some(b'f') => self.literal(vm, "false", JsValue::Bool(false)),
            Some(b'n') => self.literal(vm, "null", JsValue::Null),
            Some(b'-' | b'0'..=b'9') => self.number(vm),
            _ => Err(self.unexpected(vm)),
        }
    }

    fn literal(&mut self, vm: &mut Vm<'_>, word: &str, value: JsValue) -> RunResult<JsValue> {
        let rest = &self.bytes[self.pos..];
        if rest.starts_with(word.as_bytes()) {
            self.pos += word.len();
            Ok(value)
        } else if word.as_bytes().starts_with(rest) {
            // a prefix of the literal cut short by the end of the input
            Err(vm.syntax_error("Unexpected end of JSON input"))
        } else {
            // the first byte matched; report the first that does not
            let mismatch = rest.iter().zip(word.bytes()).take_while(|(a, b)| **a == *b).count();
            self.pos += mismatch;
            Err(self.unexpected(vm))
        }
    }

    fn number(&mut self, vm: &mut Vm<'_>) -> RunResult<JsValue> {
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
            if !self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
                return Err(self.at(vm, "No number after minus sign"));
            }
        }
        let digits_start = self.pos;
        while self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
            self.pos += 1;
        }
        if self.bytes[digits_start] == b'0' && self.pos - digits_start > 1 {
            self.pos = digits_start + 1;
            return Err(self.at(vm, "Unexpected number"));
        }
        if self.bytes.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            if !self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
                return Err(self.at(vm, "Unterminated fractional number"));
            }
            while self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
                self.pos += 1;
            }
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
                return Err(self.at(vm, "Exponent part is missing a number"));
            }
            while self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
                self.pos += 1;
            }
        }
        let number: f64 = self.text[start..self.pos].parse().map_err(|_| self.unexpected(vm))?;
        Ok(JsValue::Number(number))
    }

    fn string(&mut self, vm: &mut Vm<'_>) -> RunResult<JsString> {
        self.pos += 1; // opening quote
        let mut units: Vec<u16> = Vec::new();
        loop {
            let Some(&byte) = self.bytes.get(self.pos) else {
                return Err(self.at(vm, "Unterminated string"));
            };
            match byte {
                b'"' => {
                    self.pos += 1;
                    return Ok(JsString::from_units(&units));
                }
                b'\\' => {
                    self.pos += 1;
                    let Some(&escape) = self.bytes.get(self.pos) else {
                        return Err(self.at(vm, "Unterminated string"));
                    };
                    self.pos += 1;
                    match escape {
                        b'"' => units.push(u16::from(b'"')),
                        b'\\' => units.push(u16::from(b'\\')),
                        b'/' => units.push(u16::from(b'/')),
                        b'b' => units.push(8),
                        b'f' => units.push(12),
                        b'n' => units.push(10),
                        b'r' => units.push(13),
                        b't' => units.push(9),
                        b'u' => {
                            let mut unit = 0u16;
                            for _ in 0..4 {
                                let digit = self
                                    .bytes
                                    .get(self.pos)
                                    .and_then(|b| char::from(*b).to_digit(16))
                                    .ok_or_else(|| self.at(vm, "Bad Unicode escape"))?;
                                unit = unit * 16 + u16::try_from(digit).expect("a hex digit");
                                self.pos += 1;
                            }
                            units.push(unit);
                        }
                        _ => {
                            self.pos -= 1;
                            return Err(self.at(vm, "Bad escaped character"));
                        }
                    }
                }
                0..=0x1F => return Err(self.at(vm, "Bad control character in string literal")),
                _ => {
                    let c = self.text[self.pos..].chars().next().expect("valid utf-8");
                    let mut buffer = [0u16; 2];
                    units.extend_from_slice(c.encode_utf16(&mut buffer));
                    self.pos += c.len_utf8();
                }
            }
            vm.tracker().check_growth(units.len(), units.capacity(), 2)?;
        }
    }

    fn array(&mut self, vm: &mut Vm<'_>, depth: usize) -> RunResult<JsValue> {
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_whitespace();
        if self.bytes.get(self.pos) == Some(&b']') {
            self.pos += 1;
            return vm.new_array(items);
        }
        loop {
            self.skip_whitespace();
            match self.value(vm, depth + 1) {
                Ok(value) => items.push(value),
                Err(err) => {
                    for item in items {
                        item.drop_with(&mut vm.session.heap);
                    }
                    return Err(err);
                }
            }
            self.skip_whitespace();
            match self.bytes.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return vm.new_array(items);
                }
                _ => {
                    for item in items {
                        item.drop_with(&mut vm.session.heap);
                    }
                    return Err(self.at(vm, "Expected ',' or ']' after array element"));
                }
            }
        }
    }

    fn object(&mut self, vm: &mut Vm<'_>, depth: usize) -> RunResult<JsValue> {
        self.pos += 1;
        let object = vm.new_object();
        let JsValue::Ref(id) = &object else { unreachable!() };
        let id = *id;
        self.skip_whitespace();
        if self.bytes.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            return Ok(object);
        }
        let mut first = true;
        loop {
            self.skip_whitespace();
            if self.bytes.get(self.pos) != Some(&b'"') {
                object.drop_with(&mut vm.session.heap);
                let message = if first {
                    "Expected property name or '}'"
                } else {
                    "Expected double-quoted property name"
                };
                return Err(self.at(vm, message));
            }
            first = false;
            let key = match self.string(vm) {
                Ok(key) => key,
                Err(err) => {
                    object.drop_with(&mut vm.session.heap);
                    return Err(err);
                }
            };
            self.skip_whitespace();
            if self.bytes.get(self.pos) != Some(&b':') {
                object.drop_with(&mut vm.session.heap);
                return Err(self.at(vm, "Expected ':' after property name"));
            }
            self.pos += 1;
            self.skip_whitespace();
            let value = match self.value(vm, depth + 1) {
                Ok(value) => value,
                Err(err) => {
                    object.drop_with(&mut vm.session.heap);
                    return Err(err);
                }
            };
            let key = match key.as_array_index() {
                Some(index) => PropertyKey::Index(index),
                None => PropertyKey::Atom(vm.session.interns.intern(key, &vm.session.heap.tracker)?),
            };
            vm.define_data(id, key, value);
            self.skip_whitespace();
            match self.bytes.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(object);
                }
                _ => {
                    object.drop_with(&mut vm.session.heap);
                    return Err(self.at(vm, "Expected ',' or '}' after property value"));
                }
            }
        }
    }
}
