//! Python string views, operations and allocation.

mod fast_offsets;
mod heap_str;
mod inline_str;
mod iterator;

use std::{fmt::Write, iter, mem, ops::Range, str, str::FromStr};

pub(crate) use heap_str::HeapStr;
pub(crate) use inline_str::InlineStr;
pub(crate) use iterator::StringIterator;
use monty_macros::pyattrs;
use monty_types::{ResourceError, ResourceTracker};
pub use monty_types::{StringRepr, string_repr_fmt};

use self::fast_offsets::Anchor;
use super::{
    Bytes, CmpOrder, Dict, List, PyTrait,
    unicode_type::{casefold, is_space, lowercase, map_case, type_record, uppercase},
    unicode_type_data::TypeRecord,
};
use crate::{
    args::{ArgValues, FromArgs, FromValue, FromValueFail, StrArg},
    builtins::{Builtins, BuiltinsFunctions},
    bytecode::{CallResult, VM},
    codecs::Codec,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    hash::{HashValue, hash_python_str},
    heap::{DropGuard, DropWithContext, Heap, HeapObjectRead, HeapReader},
    identity::Identity,
    intern::{Interns, StaticStrings, StringId},
    percent_format::percent_format,
    py_attrs::{self, PyAttrs},
    py_value::PyValue,
    resource_checks::{check_estimated_size, check_replace_size, collect_checked, push_checked, repeated_len},
    str_format::{str_format, str_format_map},
    string_builder::StringBuilder,
    types::{
        LazyHeapSet, Slice, Tuple, Type, TypeRef,
        py_trait::PyObjectIdentity,
        slice::{SearchRange, search_range, slice_collect_iterator},
    },
    value::{VALUE_SIZE, Value, eq_str},
};

/// A string view that preserves Python identity.
///
/// Heap reads keep the receiver available across calls such as `__index__` without
/// holding a Rust borrow of its text during Python execution.
pub(crate) enum PyStr<'h> {
    Interned(StringId),
    Inline(InlineStr),
    Heap(HeapObjectRead<'h, HeapStr>),
}

impl<'h> PyStr<'h> {
    /// Creates a string from the `str()` constructor call.
    ///
    /// - `str()` with no args returns an empty string (even with `encoding=`)
    /// - `str(x)` converts x to its string representation using `py_str`
    /// - `str(b, encoding, errors)` decodes a bytes object via the codec registry
    pub fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
        let StrInitArgs {
            object,
            encoding,
            errors,
        } = StrInitArgs::from_args(args, vm)?;
        defer_drop!(object, vm);
        defer_drop!(encoding, vm);
        defer_drop!(errors, vm);
        if encoding.is_none() && errors.is_none() {
            return match object {
                None => Ok(Value::InternString(StringId::EMPTY)),
                Some(v) => v.py_str(vm),
            };
        }
        // Decoding mode. Type-check `encoding` then `errors` first — CPython's
        // clinic converters run before the constructor body sees the object.
        str_ctor_arg_check(encoding.as_ref(), "encoding", vm)?;
        str_ctor_arg_check(errors.as_ref(), "errors", vm)?;
        let Some(object) = object else {
            // A missing object wins over the decoding args: `str(encoding='utf-8')` is ''.
            return Ok(Value::InternString(StringId::EMPTY));
        };
        if object.is_str(vm.heap) {
            return Err(ExcType::type_error_decoding_str_not_supported());
        }
        let bytes = object
            .as_bytes(vm)
            .ok_or_else(|| ExcType::type_error_decoding_need_bytes(object.py_type_name(vm)))?;
        let encoding = ctor_str_arg(encoding.as_ref(), "utf-8", vm)?;
        let errors = ctor_str_arg(errors.as_ref(), "strict", vm)?;
        let codec = Codec::find(encoding).ok_or_else(|| ExcType::lookup_error_unknown_encoding(encoding))?;
        let s = codec.decode(bytes, errors, vm.heap.tracker())?;
        Ok(Value::from_str(s, vm.heap))
    }

    /// Extracts a string without copying its contents.
    pub(crate) fn from_value(value: &Value, vm: &VM<'h>) -> Option<Self> {
        match value {
            Value::InternString(id) => Some(Self::Interned(*id)),
            Value::InlineString(text) => Some(Self::Inline(*text)),
            Value::Ref(id) => vm.heap.read_as(*id).map(Self::Heap),
            _ => None,
        }
    }

    /// Retains the string for storage beyond this scoped view.
    pub(crate) fn clone_value(&self, heap: &HeapReader<'h>) -> Value {
        match self {
            Self::Interned(id) => Value::InternString(*id),
            Self::Inline(text) => Value::InlineString(*text),
            Self::Heap(value) => value.clone_value(heap),
        }
    }

    /// Resolves a computed attribute name against existing interned names, without inserting it.
    #[must_use]
    pub(crate) fn resolve_interned(self, vm: &VM<'h>) -> Self {
        if !matches!(self, Self::Interned(_))
            && let Some(id) = vm.interns.get_string_id_by_name(self.as_str(vm))
        {
            Self::Interned(id)
        } else {
            self
        }
    }

    /// Matches a parameter name, retaining the fast path for two interned strings.
    pub(crate) fn matches(&self, target: StringId, vm: &VM<'h>) -> bool {
        match self {
            Self::Interned(id) => *id == target,
            Self::Inline(text) => text.as_bytes() == vm.interns.get_str(target).as_bytes(),
            Self::Heap(_) => self.as_str(vm) == vm.interns.get_str(target),
        }
    }

    /// Recognizes builtin names without allocating or growing the interner.
    pub(crate) fn static_string(&self, vm: &VM<'h>) -> Option<StaticStrings> {
        match self {
            Self::Interned(id) => vm.interns.static_string(*id),
            Self::Inline(text) => StaticStrings::from_str(text.as_str()).ok(),
            Self::Heap(_) => StaticStrings::from_str(self.as_str(vm)).ok(),
        }
    }

    /// ASCII strings use byte coordinates directly.
    fn is_ascii(&self, vm: &VM<'h>) -> bool {
        match self {
            PyStr::Heap(heap_string) => heap_string.get(vm.heap).is_ascii(),
            PyStr::Interned(id) => vm.interns.str_is_ascii(*id),
            PyStr::Inline(text) => text.is_ascii(),
        }
    }

    fn checked_is_ascii(&self, vm: &VM<'h>) -> RunResult<bool> {
        let tracker = vm.heap.tracker();
        match self {
            Self::Heap(value) if tracker.has_time_limit() => {
                Ok(value.get(vm.heap).checked_is_ascii(|| tracker.check_time())?)
            }
            _ => Ok(self.is_ascii(vm)),
        }
    }

    /// Reuses cached counts and counts short strings on demand.
    fn known_char_len(&self, vm: &VM<'h>) -> Option<usize> {
        match self {
            Self::Heap(value) => value.get(vm.heap).known_char_len(),
            Self::Interned(id) => vm.interns.known_str_char_len(*id),
            Self::Inline(text) => Some(text.char_len()),
        }
    }

    fn checked_char_len(&self, vm: &VM<'h>) -> RunResult<usize> {
        let check_time = || vm.heap.tracker().check_time();
        match self {
            Self::Heap(value) => Ok(value.get(vm.heap).checked_char_len(check_time)?),
            Self::Interned(id) => match vm.interns.known_str_char_len(*id) {
                Some(len) => Ok(len),
                None => Ok(fast_offsets::count_chars(vm.interns.get_str(*id), check_time)?),
            },
            Self::Inline(text) => Ok(text.char_len()),
        }
    }

    /// Small indices on uncached heap strings need only a bounded scan from one end.
    /// Longer scans poll the execution deadline.
    fn character_at(&self, index: i64, vm: &VM<'h>) -> RunResult<Option<char>> {
        let text = self.as_str(vm);
        // Reading the first or last character takes at most four bytes.
        if index == 0 {
            return Ok(text.chars().next());
        }
        if index == -1 {
            return Ok(text.chars().next_back());
        }
        let Ok(magnitude) = usize::try_from(index.unsigned_abs()) else {
            return Ok(None);
        };
        let from_end = index < 0;
        let distance = if from_end { magnitude - 1 } else { magnitude };
        // Each character takes at least one byte, so the byte length can reject a distant index.
        if distance >= text.len() {
            return Ok(None);
        }
        let characters = match self.known_char_len(vm) {
            Some(characters) => characters,
            // Cap the probe at 512 UTF-8 bytes so a small lookup can skip the full count.
            None if distance < 128 => {
                return Ok(if from_end {
                    text.chars().nth_back(distance)
                } else {
                    text.chars().nth(distance)
                });
            }
            None => self.checked_char_len(vm)?,
        };
        if distance >= characters {
            return Ok(None);
        }
        let index = if from_end { characters - 1 - distance } else { distance };
        if characters == text.len() {
            return Ok(Some(char::from(text.as_bytes()[index])));
        }
        if matches!(self, Self::Inline(_)) {
            return Ok(text.chars().nth(index));
        }
        let byte = fast_offsets::byte_offset(text, characters, None, index, || vm.heap.tracker().check_time())?;
        Ok(text[byte..].chars().next())
    }

    /// Converts normalized character bounds to bytes and retains the start coordinate for search results.
    /// `(0, usize::MAX)` selects the whole string using byte length alone.
    fn byte_range(&self, start: usize, end: usize, vm: &VM<'h>) -> RunResult<(Anchor, usize)> {
        let text = self.as_str(vm);
        if end == usize::MAX {
            debug_assert_eq!(start, 0);
            return Ok((Anchor { character: 0, byte: 0 }, text.len()));
        }

        let characters = self.checked_char_len(vm)?;
        if characters == text.len() {
            return Ok((
                Anchor {
                    character: start,
                    byte: start,
                },
                end,
            ));
        }
        let check_time = || vm.heap.tracker().check_time();
        let start_byte = fast_offsets::byte_offset(text, characters, None, start, check_time)?;
        let start = Anchor {
            character: start,
            byte: start_byte,
        };
        // Nearby bounds can reuse the start lookup. A distant end may be closer to a string endpoint.
        let anchor = (end - start.character <= end.min(characters - end)).then_some(start);
        let end_byte = fast_offsets::byte_offset(text, characters, anchor, end, check_time)?;
        Ok((start, end_byte))
    }

    /// The byte range of the characters `pos..endpos`, clamped into the string as `re`'s
    /// `pos` and `endpos` are, or `None` when `pos` is past `endpos`.
    ///
    /// A range covering the whole string needs only the byte length; others reuse the
    /// cached character count and the fast offset scan.
    pub(crate) fn clamped_byte_range(&self, pos: i64, endpos: i64, vm: &VM<'h>) -> RunResult<Option<Range<usize>>> {
        let bytes = self.as_str(vm).len();
        // A string has no more characters than bytes, so these bounds cover all of it.
        if pos <= 0 && i64::try_from(bytes).is_ok_and(|bytes| endpos >= bytes) {
            return Ok(Some(0..bytes));
        }
        let characters = self.checked_char_len(vm)?;
        Ok(match clamped_range(pos, endpos, characters) {
            None => None,
            Some(range) if range == (0..characters) => Some(0..bytes),
            Some(range) => {
                let (start, end) = self.byte_range(range.start, range.end, vm)?;
                Some(start.byte..end)
            }
        })
    }

    /// Converts a search match at or after the search start to a character index.
    /// Both offsets lie on UTF-8 boundaries.
    fn char_index_of(&self, byte_offset: usize, start: Anchor, vm: &VM<'h>) -> RunResult<usize> {
        // A match at the search start already has a character index.
        if byte_offset == start.byte {
            return Ok(start.character);
        }
        let text = self.as_str(vm);
        let check_time = || vm.heap.tracker().check_time();
        if self.checked_is_ascii(vm)? {
            return Ok(byte_offset);
        }
        // The shorter suffix saves work only when we can subtract it from a cached total.
        if text.len() - byte_offset < byte_offset - start.byte
            && let Some(characters) = self.known_char_len(vm)
        {
            return Ok(characters - fast_offsets::count_chars(&text[byte_offset..], check_time)?);
        }
        Ok(start.character + fast_offsets::count_chars(&text[start.byte..byte_offset], check_time)?)
    }

    /// Borrows the text only for the duration of the heap borrow.
    pub(crate) fn as_str<'a>(&'a self, vm: &'a VM<'h>) -> &'a str {
        match self {
            Self::Interned(id) => vm.interns.get_str(*id),
            Self::Inline(text) => text.as_str(),
            Self::Heap(heap_string) => heap_string.get(vm.heap).as_str(),
        }
    }
}

pub(crate) fn str_new(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let (class, args) = match py_attrs::take_receiver(args) {
        Ok(parts) => parts,
        Err(args) => {
            args.drop_with(vm);
            return Err(ExcType::type_error("str.__new__(): not enough arguments"));
        }
    };
    defer_drop!(class, vm);
    match TypeRef::from_value(class, vm.heap) {
        Some(TypeRef::Native(Type::Str)) => PyStr::init(vm, args),
        Some(ty) => {
            args.drop_with(vm);
            let name = ty.dunder_name(vm.heap, vm.interns);
            Err(ExcType::type_error(format!(
                "str.__new__({name}): {name} is not a subtype of str"
            )))
        }
        None => {
            args.drop_with(vm);
            Err(ExcType::type_error(format!(
                "str.__new__(X): X is not a type object ({})",
                class.py_type_name(vm)
            )))
        }
    }
}

impl PyObjectIdentity for PyStr<'_> {
    fn py_identity(&self) -> Identity {
        match self {
            Self::Interned(id) => Identity::InternString(id.index()),
            Self::Inline(text) => Identity::InlineString(*text),
            Self::Heap(heap_string) => heap_string.py_identity(),
        }
    }
}

impl<'h> PyTrait<'h> for PyStr<'h> {
    fn py_is_iterable(&self, _vm: &VM<'h>) -> bool {
        true
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        match self {
            Self::Interned(id) => Ok(CallResult::Value(StringIterator::from_intern(*id, vm))),
            Self::Inline(text) => Ok(CallResult::Value(StringIterator::from_inline(*text, vm))),
            Self::Heap(heap_string) => Ok(CallResult::Value(StringIterator::from_heap(
                heap_string.id(),
                self.is_ascii(vm),
                vm,
            ))),
        }
    }

    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        match self {
            Self::Interned(id) => Ok(Some(vm.interns.str_hash(*id))),
            Self::Inline(text) => Ok(Some(hash_python_str(text.as_str()))),
            Self::Heap(heap_string) => Ok(Some(heap_string.get(vm.heap).hash())),
        }
    }

    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::Str.into()
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        Ok(eq_str(self.as_str(vm), other, vm))
    }

    fn py_str(&self, vm: &mut VM<'h>) -> RunResult<Value> {
        Ok(self.clone_value(vm.heap))
    }

    fn py_len(&self, vm: &VM<'h>) -> RunResult<Option<usize>> {
        self.checked_char_len(vm).map(Some)
    }

    fn py_bool(&self, vm: &mut VM<'h>) -> RunResult<bool> {
        Ok(!self.as_str(vm).is_empty())
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        Ok(string_repr_fmt(self.as_str(vm), f)?)
    }

    fn py_contains_impl(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        str_contains(self.as_str(vm), item, vm.heap, vm.interns).map(Some)
    }

    fn py_mul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(count) = other.py_value(vm).repeat_count(vm)? else {
            return Ok(None);
        };
        repeat_str(self, count, vm).map(Some)
    }

    fn py_rmul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.py_mul_impl(other, vm)
    }

    fn py_add_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        str_add(self.as_str(vm), self.is_ascii(vm), other, vm)
    }

    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        str_getitem(self, key, vm)
    }

    fn py_mod_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let template = copy_format_template(self.as_str(vm), vm.heap.tracker())?;
        percent_format(&template, other, vm).map(Some)
    }

    fn py_cmp(&self, other: &Self, vm: &mut VM<'h>) -> RunResult<CmpOrder> {
        Ok(CmpOrder::Ordered(self.as_str(vm).cmp(other.as_str(vm))))
    }
}

/// Argument shape for `str(object='', encoding='utf-8', errors='strict')`.
///
/// `encoding`/`errors` are raw `Value`s validated in the body: CPython's
/// `unicode_new` names a wrong type by its `tp_name` (`must be str, not
/// NoneType`), not `_PyArg_BadArgument`'s `None` special case, so the macro's
/// `bad_arg_named` wording can't be used. `vectorcall` + `at_most_total`
/// model `unicode_vectorcall`'s dual arity wording.
#[derive(FromArgs)]
#[from_args(name = "str", at_most_total, vectorcall)]
struct StrInitArgs {
    #[from_args(default)]
    object: Option<Value>,
    #[from_args(default)]
    encoding: Option<Value>,
    #[from_args(default)]
    errors: Option<Value>,
}

/// Rejects a non-str `encoding`/`errors` argument to `str()` with CPython's
/// `str() argument '{name}' must be str, not {tp_name}` wording.
fn str_ctor_arg_check(arg: Option<&Value>, name: &str, vm: &VM<'_>) -> RunResult<()> {
    match arg {
        Some(v) if !v.is_str(vm.heap) => Err(ExcType::type_error_bad_arg_named(
            "str",
            name,
            "str",
            v.py_type_name(vm),
        )),
        _ => Ok(()),
    }
}

/// Borrows a validated (str-typed) optional constructor argument's text,
/// falling back to `default` when the argument was absent.
fn ctor_str_arg<'a>(arg: Option<&'a Value>, default: &'a str, vm: &'a VM<'_>) -> RunResult<&'a str> {
    match arg {
        None => Ok(default),
        Some(v) => v.try_as_str(vm),
    }
}

impl Value {
    /// Creates a Python string from Rust text.
    ///
    /// Zero- and one-byte inputs use reserved `InternString` IDs directly, with no interner access.
    /// Inputs of 2–15 bytes use `InlineString`.
    /// Longer inputs use `HeapStr`, moving owned text into storage when possible.
    pub(crate) fn from_str(text: impl AsRef<str> + Into<Box<str>>, heap: &Heap) -> Self {
        Self::from_str_with_ascii(text, None, heap)
    }

    /// Uses the caller's ASCII status when known.
    fn from_str_with_ascii(text: impl AsRef<str> + Into<Box<str>>, ascii: Option<bool>, heap: &Heap) -> Self {
        let bytes = text.as_ref().as_bytes();
        match bytes.len() {
            0 => Self::InternString(StringId::EMPTY),
            1 => Self::InternString(StringId::from_ascii(bytes[0])),
            2..=InlineStr::CAPACITY => {
                let text = text.as_ref();
                let inline = InlineStr::with_ascii(text, ascii).expect("length checked above");
                Self::InlineString(inline)
            }
            _ => match ascii {
                Some(ascii) => Self::allocate(HeapStr::with_ascii(ascii, text.into()), heap),
                None => allocate_string_on_heap(text, heap),
            },
        }
    }

    /// Encodes one Unicode scalar on the stack and creates a Python string.
    pub(crate) fn from_char(character: char, heap: &Heap) -> Self {
        let mut utf8 = [0; 4];
        let text: &str = character.encode_utf8(&mut utf8);
        Self::from_str(text, heap)
    }

    /// Concatenates fragments into a stack buffer and grows on the heap if needed.
    fn from_str_fragments<'a>(
        fragments: impl IntoIterator<Item = &'a str>,
        ascii: Option<bool>,
        heap: &HeapReader<'_>,
    ) -> RunResult<Self> {
        let mut fragments = fragments.into_iter().fuse();
        let mut bytes = [0; InlineStr::CAPACITY];
        let mut len = 0;
        let mut spill = None;
        for fragment in fragments.by_ref() {
            let end = len + fragment.len();
            let Some(target) = bytes.get_mut(len..end) else {
                spill = Some(fragment);
                break;
            };
            target.copy_from_slice(fragment.as_bytes());
            len = end;
        }

        let prefix = str::from_utf8(&bytes[..len]).expect("copied whole UTF-8 fragments");
        let Some(fragment) = spill else {
            return Ok(Self::from_str_with_ascii(prefix, ascii, heap));
        };

        // Reserve room for both operands in a two-string concatenation.
        let next = fragments.next().unwrap_or_default();
        let capacity = len.saturating_add(fragment.len()).saturating_add(next.len());
        check_estimated_size(capacity, heap.tracker())?;
        let mut text = String::new();
        text.try_reserve_exact(capacity)
            .map_err(|_| ExcType::allocation_too_large())?;
        text.push_str(prefix);
        text.push_str(fragment);
        text.push_str(next);

        let mut builder = StringBuilder::from_existing(text, heap.tracker());
        for fragment in fragments {
            builder.push_str(fragment)?;
        }
        Ok(Self::from_str_with_ascii(builder.finish_raw()?, ascii, heap))
    }
}

/// Forces heap storage even for short strings.
pub fn allocate_string_on_heap(s: impl Into<Box<str>>, heap: &Heap) -> Value {
    Value::allocate(HeapStr::new(s.into()), heap)
}

/// Repeats a string after checking its total length and allocation size.
fn repeat_str<'h>(value: &PyStr<'h>, count: usize, vm: &VM<'h>) -> RunResult<Value> {
    let text = value.as_str(vm);
    let total = repeated_len(text.len(), count, 1).map_err(|_| ExcType::repeated_string_too_long())?;
    if total == 0 {
        return Ok(Value::InternString(StringId::EMPTY));
    }
    if total <= InlineStr::CAPACITY {
        return Value::from_str_fragments(iter::repeat_n(text, count), None, vm.heap);
    }

    check_estimated_size(total, vm.heap.tracker())?;
    let mut repeated = String::new();
    repeated
        .try_reserve_exact(total)
        .map_err(|_| ExcType::allocation_too_large())?;
    repeated.push_str(text);
    // Each pass copies whole repetitions, so every cut is a UTF-8 boundary.
    while repeated.len() < total {
        repeated.extend_from_within(..repeated.len().min(total - repeated.len()));
    }

    Ok(Value::allocate(
        HeapStr::with_ascii(value.is_ascii(vm), repeated.into_boxed_str()),
        vm.heap,
    ))
}

/// Concatenation shared by logical string views and concrete heap dispatch.
fn str_add(s: &str, ascii: bool, other: &Value, vm: &VM<'_>) -> RunResult<Option<Value>> {
    match PyStr::from_value(other, vm) {
        Some(other) => {
            let text = other.as_str(vm);
            let ascii = ascii && other.is_ascii(vm);
            Value::from_str_fragments([s, text], Some(ascii), vm.heap).map(Some)
        }
        None => Ok(None),
    }
}

/// Indexes protected text, allowing `__index__` to execute before borrowing it.
///
fn str_getitem<'h>(s: &PyStr<'h>, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
    if let Some(slice) = key.get_as::<Slice>(vm.heap) {
        let text = s.as_str(vm);
        let length = s.checked_char_len(vm)?;
        let ascii = length == text.len();
        if slice.step.unwrap_or(1) == 1 {
            let (start, stop, _) = slice.indices(length)?;
            if start >= stop {
                return Ok(Value::from_str("", vm.heap));
            }
            let start = usize::try_from(start).expect("normalized slice start");
            let stop = usize::try_from(stop).expect("normalized slice stop");
            let (start, stop) = s.byte_range(start, stop, vm)?;
            let result = &text[start.byte..stop];
            // Contiguous slices copy UTF-8 directly, without collecting characters.
            let result_ascii = (ascii || result.len() == text.len()).then_some(ascii);
            return Ok(Value::from_str_with_ascii(result, result_ascii, vm.heap));
        }
        let result: Box<str> = if ascii {
            // Byte iterators count and skip in O(1), unlike `chars()`.
            slice_collect_iterator(vm, slice, text.bytes(), char::from)?
        } else {
            slice_collect_iterator(vm, slice, text.chars(), |c| c)?
        };
        let result_ascii = (ascii || result.len() == text.len()).then_some(ascii);
        Ok(Value::from_str_with_ascii(result, result_ascii, vm.heap))
    } else {
        let index = key.as_index(vm, Type::Str)?;
        let character = s.character_at(index, vm)?.ok_or_else(ExcType::str_index_error)?;
        Ok(Value::from_char(character, vm.heap))
    }
}

const FORMAT_TEMPLATE_COPY_CHUNK: usize = 64 * 1024;

/// Copies a formatting template with resource checks before Python callbacks can mutate the heap.
pub(crate) fn copy_format_template(template: &str, tracker: &ResourceTracker) -> RunResult<String> {
    tracker.check_time()?;
    let mut copy = StringBuilder::with_capacity(template.len(), tracker)?;
    let mut start = 0;
    while start < template.len() {
        tracker.check_time()?;
        let mut end = start.saturating_add(FORMAT_TEMPLATE_COPY_CHUNK).min(template.len());
        while !template.is_char_boundary(end) {
            end -= 1;
        }
        copy.push_str(&template[start..end])?;
        start = end;
    }
    tracker.check_time()?;
    copy.finish_raw()
}

/// Appends the translation of one character: nothing for `None`, a code point for an int, the text for a str.
fn push_mapped(builder: &mut StringBuilder<'_>, mapped: &Value, vm: &VM<'_>) -> RunResult<()> {
    match mapped.py_value(vm) {
        PyValue::None => {}
        PyValue::Str(text) => builder.push_str(text.as_str(vm))?,
        PyValue::Bool(flag) => builder.push(char::from(u8::from(flag)))?,
        PyValue::Int(int) => {
            // Surrogates are not `char`s, so they are rejected like out-of-range values.
            let code = int
                .to_i64(vm)
                .and_then(|n| u32::try_from(n).ok())
                .and_then(char::from_u32);
            builder.push(code.ok_or_else(ExcType::value_error_translate_range)?)?;
        }
        _ => return Err(ExcType::type_error_translate_value()),
    }
    Ok(())
}

/// Argument shape for `str.maketrans(x, y=None, z=None, /)`.
///
/// CPython parses it with `PyArg_UnpackTuple` (the arity wording) after clinic-converting `y` and `z` to `str`
/// (the `bad_arg` wording). It is a static method, so `kwarg_error_name` reports `str.maketrans()`.
#[derive(FromArgs)]
#[from_args(name = "maketrans", style = unpack, bad_arg, kwarg_error_name = "str.maketrans")]
struct MaketransArgs {
    #[from_args(pos_only)]
    x: Value,
    #[from_args(pos_only, default)]
    y: Option<StrArg>,
    #[from_args(pos_only, default)]
    z: Option<StrArg>,
}

/// Pairs `from[i]` with `to[i]` as code points, then maps every character of `deleted` to `None`.
fn code_point_pairs(from: &str, to: &str, deleted: &str) -> RunResult<Vec<(Value, Value)>> {
    if from.chars().count() != to.chars().count() {
        return Err(ExcType::value_error_maketrans_lengths());
    }
    let code = |c: char| Value::Int(i64::from(u32::from(c)));
    Ok(from
        .chars()
        .zip(to.chars())
        .map(|(f, t)| (code(f), code(t)))
        .chain(deleted.chars().map(|c| (code(c), Value::None)))
        .collect())
}

/// Copies the pairs of a one-argument `maketrans` dict, turning single-character str keys into code points.
fn dict_pairs(x: &Value, vm: &mut VM<'_>) -> RunResult<Vec<(Value, Value)>> {
    let Some(dict) = x.read_as::<Dict>(vm.heap) else {
        return Err(ExcType::type_error_maketrans_dict());
    };
    let pairs = dict.clone_all_pairs(vm)?;
    let mut guard = DropGuard::new(pairs, vm);
    let (pairs, vm) = guard.as_parts_mut();
    for (key, _) in pairs.iter_mut() {
        let code = match key.as_str(vm) {
            Some(text) => {
                let mut chars = text.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) => Some(Value::Int(i64::from(u32::from(c)))),
                    _ => return Err(ExcType::value_error_maketrans_key_length()),
                }
            }
            None if matches!(key.py_value(vm), PyValue::Int(_) | PyValue::Bool(_)) => None,
            None => return Err(ExcType::type_error_maketrans_key_type()),
        };
        if let Some(code) = code {
            mem::replace(key, code).drop_with(vm);
        }
    }
    Ok(guard.into_inner())
}

#[pyattrs]
impl<'h> PyAttrs<'h> for PyStr<'h> {
    type Receiver = PyStr<'h>;

    #[pyvalue(DunderNew)]
    fn __new__(_vm: &mut VM<'_>) -> Value {
        Value::Builtin(Builtins::Function(BuiltinsFunctions::StrNew))
    }

    #[pymethod(DunderStr)]
    fn __str__(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.__str__", vm.heap)?;
        s.py_str(vm)
    }

    #[pymethod(DunderRepr)]
    fn __repr__(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.__repr__", vm.heap)?;
        s.py_repr(vm)
    }

    #[pymethod(DunderFormat)]
    fn __format__(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let spec = args.get_one_arg("str.__format__", vm.heap)?;
        defer_drop!(spec, vm);
        let spec = spec.as_str(vm).ok_or_else(|| {
            ExcType::type_error(format!(
                "__format__() argument must be str, not {}",
                spec.py_type_name(vm)
            ))
        })?;
        let formatted = vm.format_runtime_string(s.as_str(vm), spec)?;
        Ok(Value::from_str(formatted, vm.heap))
    }

    #[pymethod(DunderLen)]
    fn __len__(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.__len__", vm.heap)?;
        Ok(Value::Int(
            i64::try_from(s.checked_char_len(vm)?).map_err(|_| ExcType::overflow_c_ssize_t())?,
        ))
    }

    #[pymethod(DunderHash)]
    fn __hash__(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.__hash__", vm.heap)?;
        Ok(Value::Int(s.py_hash(vm)?.expect("str is hashable").raw().cast_signed()))
    }

    #[pymethod(DunderIter)]
    fn __iter__(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        args.check_zero_args("str.__iter__", vm.heap)?;
        s.py_iter(vm)
    }

    #[pymethod(DunderGetitem)]
    fn __getitem__(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let key = args.get_one_arg("str.__getitem__", vm.heap)?;
        defer_drop!(key, vm);
        s.py_getitem(key, vm)
    }

    #[pymethod(DunderContains)]
    fn __contains__(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let item = args.get_one_arg("str.__contains__", vm.heap)?;
        defer_drop!(item, vm);
        str_contains(s.as_str(vm), item, vm.heap, vm.interns).map(Value::Bool)
    }

    #[pymethod(DunderEq)]
    fn __eq__(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("str.__eq__", vm.heap)?;
        defer_drop!(other, vm);
        Ok(eq_str(s.as_str(vm), other, vm).map_or(Value::NotImplemented, Value::Bool))
    }

    #[pymethod(DunderLt)]
    fn __lt__(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("str.__lt__", vm.heap)?;
        defer_drop!(other, vm);
        Ok(other.as_str(vm).map_or(Value::NotImplemented, |other| {
            Value::Bool(s.as_str(vm).cmp(other).is_lt())
        }))
    }

    #[pymethod(DunderLe)]
    fn __le__(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("str.__le__", vm.heap)?;
        defer_drop!(other, vm);
        Ok(other.as_str(vm).map_or(Value::NotImplemented, |other| {
            Value::Bool(s.as_str(vm).cmp(other).is_le())
        }))
    }

    #[pymethod(DunderGt)]
    fn __gt__(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("str.__gt__", vm.heap)?;
        defer_drop!(other, vm);
        Ok(other.as_str(vm).map_or(Value::NotImplemented, |other| {
            Value::Bool(s.as_str(vm).cmp(other).is_gt())
        }))
    }

    #[pymethod(DunderGe)]
    fn __ge__(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("str.__ge__", vm.heap)?;
        defer_drop!(other, vm);
        Ok(other.as_str(vm).map_or(Value::NotImplemented, |other| {
            Value::Bool(s.as_str(vm).cmp(other).is_ge())
        }))
    }

    #[pymethod(DunderAdd)]
    fn __add__(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("str.__add__", vm.heap)?;
        defer_drop!(other, vm);
        s.py_add_impl(other, vm)?
            .ok_or_else(|| ExcType::binary_type_error("+", Type::Str.into(), "str", other.py_type_name(vm)))
    }

    #[pymethod(DunderMul)]
    fn __mul__(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("str.__mul__", vm.heap)?;
        defer_drop!(other, vm);
        s.py_mul_impl(other, vm)?
            .ok_or_else(|| ExcType::type_error_not_integer(&other.py_type_name(vm)))
    }

    #[pymethod(DunderRmul)]
    fn __rmul__(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("str.__rmul__", vm.heap)?;
        defer_drop!(other, vm);
        s.py_rmul_impl(other, vm)?
            .ok_or_else(|| ExcType::type_error_not_integer(&other.py_type_name(vm)))
    }

    #[pymethod(DunderMod)]
    fn __mod__(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("str.__mod__", vm.heap)?;
        defer_drop!(other, vm);
        Ok(s.py_mod_impl(other, vm)?.unwrap_or(Value::NotImplemented))
    }

    /// Copies the receiver before lookups can run Python code that re-enters the heap.
    #[pymethod(Translate)]
    fn translate(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        // A `METH_O` function in CPython: keywords are rejected before the argument count is checked.
        if args.has_kwargs() {
            args.drop_with(vm);
            return Err(ExcType::type_error_no_kwargs("str.translate"));
        }
        let table = args.get_one_arg("str.translate", vm.heap)?;
        defer_drop!(table, vm);
        let tracker = vm.heap.tracker();
        let text = copy_format_template(s.as_str(vm), tracker)?;
        let mut builder = StringBuilder::with_capacity(text.len(), tracker)?;
        for (i, c) in text.chars().enumerate() {
            tracker.check_time_every(i)?;
            let key = Value::Int(i64::from(u32::from(c)));
            // `None` is a lookup miss, which keeps the character.
            let mapped = match table.py_getitem(&key, vm) {
                Ok(mapped) => Some(mapped),
                Err(RunError::Exc(raise)) if Type::from(raise.exc.exc_type()).is_subclass_of(Type::LookupError) => None,
                Err(error) => return Err(error),
            };
            defer_drop!(mapped, vm);
            match mapped {
                Some(mapped) => push_mapped(&mut builder, mapped, vm)?,
                None => builder.push(c)?,
            }
        }
        builder.finish(vm.heap)
    }

    #[pyclassmethod(Maketrans)]
    fn maketrans(_: StaticStrings, _: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        let MaketransArgs { x, y, z } = MaketransArgs::from_args(args, vm)?;
        defer_drop!(x, vm);
        defer_drop!(y, vm);
        defer_drop!(z, vm);
        let pairs = match y {
            Some(y) => {
                let from = x.as_str(vm).ok_or_else(ExcType::type_error_maketrans_first_str)?;
                let to = y.as_str(vm);
                let deleted = z.as_ref().map_or("", |z| z.as_str(vm));
                code_point_pairs(from, to, deleted)?
            }
            None => dict_pairs(x, vm)?,
        };
        Ok(CallResult::Value(Dict::allocate_from_pairs(pairs, vm)?))
    }

    #[pymethod(Lower)]
    fn lower(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.lower", vm.heap)?;
        let result = lowercase(s.as_str(vm), vm.heap.tracker())?;
        Ok(Value::from_str(result, vm.heap))
    }

    #[pymethod(Upper)]
    fn upper(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.upper", vm.heap)?;
        let result = uppercase(s.as_str(vm), vm.heap.tracker())?;
        Ok(Value::from_str(result, vm.heap))
    }

    #[pymethod(Capitalize)]
    fn capitalize(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.capitalize", vm.heap)?;
        let s = s.as_str(vm);
        let result = map_case(s, vm.heap.tracker(), |out, i, c| {
            if i == 0 {
                type_record(c).push_title(out, c);
            } else {
                type_record(c).push_lower(out, s, i, c);
            }
        })?;
        Ok(Value::from_str(result, vm.heap))
    }

    #[pymethod(Title)]
    fn title(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.title", vm.heap)?;
        let s = s.as_str(vm);
        let mut prev_is_cased = false;
        let result = map_case(s, vm.heap.tracker(), |out, i, c| {
            let record = type_record(c);
            if prev_is_cased {
                record.push_lower(out, s, i, c);
            } else {
                record.push_title(out, c);
            }
            prev_is_cased = record.is_cased();
        })?;
        Ok(Value::from_str(result, vm.heap))
    }

    #[pymethod(Swapcase)]
    fn swapcase(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.swapcase", vm.heap)?;
        let s = s.as_str(vm);
        let result = map_case(s, vm.heap.tracker(), |out, i, c| {
            let record = type_record(c);
            if record.is_upper() {
                record.push_lower(out, s, i, c);
            } else if record.is_lower() {
                record.push_upper(out, c);
            } else {
                out.push(c);
            }
        })?;
        Ok(Value::from_str(result, vm.heap))
    }

    #[pymethod(Casefold)]
    fn casefold(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.casefold", vm.heap)?;
        let result = casefold(s.as_str(vm), vm.heap.tracker())?;
        Ok(Value::from_str(result, vm.heap))
    }

    #[pymethod(Isalpha)]
    fn isalpha(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.isalpha", vm.heap)?;
        Ok(Value::Bool(all_chars(s.as_str(vm), TypeRecord::is_alpha)))
    }

    #[pymethod(Isdigit)]
    fn isdigit(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.isdigit", vm.heap)?;
        Ok(Value::Bool(all_chars(s.as_str(vm), TypeRecord::is_digit)))
    }

    #[pymethod(Isalnum)]
    fn isalnum(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.isalnum", vm.heap)?;
        let result = all_chars(s.as_str(vm), |record| {
            record.is_alpha() || record.is_decimal() || record.is_digit() || record.is_numeric()
        });
        Ok(Value::Bool(result))
    }

    #[pymethod(Isnumeric)]
    fn isnumeric(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.isnumeric", vm.heap)?;
        Ok(Value::Bool(all_chars(s.as_str(vm), TypeRecord::is_numeric)))
    }

    #[pymethod(Isspace)]
    fn isspace(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.isspace", vm.heap)?;
        Ok(Value::Bool(all_chars(s.as_str(vm), TypeRecord::is_space)))
    }

    #[pymethod(Islower)]
    fn islower(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.islower", vm.heap)?;
        let s = s.as_str(vm);
        let mut has_cased = false;
        for c in s.chars() {
            let record = type_record(c);
            if record.is_upper() || record.is_title() {
                return Ok(Value::Bool(false));
            }
            has_cased |= record.is_lower();
        }
        Ok(Value::Bool(has_cased))
    }

    #[pymethod(Isupper)]
    fn isupper(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.isupper", vm.heap)?;
        let s = s.as_str(vm);
        let mut has_cased = false;
        for c in s.chars() {
            let record = type_record(c);
            if record.is_lower() || record.is_title() {
                return Ok(Value::Bool(false));
            }
            has_cased |= record.is_upper();
        }
        Ok(Value::Bool(has_cased))
    }

    #[pymethod(Isascii)]
    fn isascii(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.isascii", vm.heap)?;
        Ok(Value::Bool(s.checked_is_ascii(vm)?))
    }

    #[pymethod(Isdecimal)]
    fn isdecimal(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.isdecimal", vm.heap)?;
        Ok(Value::Bool(all_chars(s.as_str(vm), TypeRecord::is_decimal)))
    }

    /// Implements Python's `str.find(sub, start?, end?)` method.
    ///
    /// Returns the lowest index in the string where substring sub is found within
    /// the slice s[start:end]. Returns -1 if sub is not found.
    #[pymethod(Find)]
    fn find(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (sub, range) = parse_search_args("str.find", s, args, vm)?;
        let Some((start, end)) = range else {
            // `start` past `end` finds nothing: `'abc'.find('', 4) == -1`
            return Ok(Value::Int(-1));
        };
        let text = s.as_str(vm);
        let (start, end_byte) = s.byte_range(start, end, vm)?;
        let slice = &text[start.byte..end_byte];
        let result = match slice.find(&sub) {
            Some(pos) => {
                let char_pos = s.char_index_of(start.byte + pos, start, vm)?;
                i64::try_from(char_pos).unwrap_or(i64::MAX)
            }
            None => -1,
        };
        Ok(Value::Int(result))
    }

    /// Implements Python's `str.rfind(sub, start?, end?)` method.
    ///
    /// Returns the highest index in the string where substring sub is found within
    /// the slice s[start:end]. Returns -1 if sub is not found.
    #[pymethod(Rfind)]
    fn rfind(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (sub, range) = parse_search_args("str.rfind", s, args, vm)?;
        let Some((start, end)) = range else {
            // `start` past `end` finds nothing: `'abc'.rfind('', 4) == -1`
            return Ok(Value::Int(-1));
        };
        let text = s.as_str(vm);
        let (start, end_byte) = s.byte_range(start, end, vm)?;
        let slice = &text[start.byte..end_byte];
        let result = match slice.rfind(&sub) {
            Some(pos) => {
                let char_pos = s.char_index_of(start.byte + pos, start, vm)?;
                i64::try_from(char_pos).unwrap_or(i64::MAX)
            }
            None => -1,
        };
        Ok(Value::Int(result))
    }

    /// Implements Python's `str.index(sub, start?, end?)` method.
    ///
    /// Like find(), but raises ValueError when the substring is not found.
    #[pymethod(Index)]
    fn index(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (sub, range) = parse_search_args("str.index", s, args, vm)?;
        let Some((start, end)) = range else {
            // `start` past `end` finds nothing: `'abc'.index('', 4)` raises `ValueError`
            return Err(ExcType::value_error_substring_not_found());
        };
        let text = s.as_str(vm);
        let (start, end_byte) = s.byte_range(start, end, vm)?;
        let slice = &text[start.byte..end_byte];
        match slice.find(&sub) {
            Some(pos) => {
                let char_pos = s.char_index_of(start.byte + pos, start, vm)?;
                let result = i64::try_from(char_pos).unwrap_or(i64::MAX);
                Ok(Value::Int(result))
            }
            None => Err(ExcType::value_error_substring_not_found()),
        }
    }

    /// Implements Python's `str.rindex(sub, start?, end?)` method.
    ///
    /// Like rfind(), but raises ValueError when the substring is not found.
    #[pymethod(Rindex)]
    fn rindex(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (sub, range) = parse_search_args("str.rindex", s, args, vm)?;
        let Some((start, end)) = range else {
            // `start` past `end` finds nothing: `'abc'.rindex('', 4)` raises `ValueError`
            return Err(ExcType::value_error_substring_not_found());
        };
        let text = s.as_str(vm);
        let (start, end_byte) = s.byte_range(start, end, vm)?;
        let slice = &text[start.byte..end_byte];
        match slice.rfind(&sub) {
            Some(pos) => {
                let char_pos = s.char_index_of(start.byte + pos, start, vm)?;
                let result = i64::try_from(char_pos).unwrap_or(i64::MAX);
                Ok(Value::Int(result))
            }
            None => Err(ExcType::value_error_substring_not_found()),
        }
    }

    /// Implements Python's `str.count(sub, start?, end?)` method.
    ///
    /// Returns the number of non-overlapping occurrences of substring sub in
    /// the string s[start:end].
    #[pymethod(Count)]
    fn count(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (sub, range) = parse_search_args("str.count", s, args, vm)?;
        let Some((start, end)) = range else {
            // `start` past `end` counts nothing: `'abc'.count('', 2, 1) == 0`
            return Ok(Value::Int(0));
        };
        let text = s.as_str(vm);
        let (start, end_byte) = s.byte_range(start, end, vm)?;
        let slice = &text[start.byte..end_byte];
        let count = if sub.is_empty() {
            // Empty needles match at every character boundary, including the end.
            if end == usize::MAX {
                s.checked_char_len(vm)? + 1
            } else {
                end - start.character + 1
            }
        } else {
            slice.matches(&sub).count()
        };
        let result = i64::try_from(count).unwrap_or(i64::MAX);
        Ok(Value::Int(result))
    }

    /// Implements Python's `str.startswith(prefix, start?, end?)` method.
    ///
    /// Returns True if the string starts with the prefix, otherwise returns False.
    /// The prefix argument can be a string or a tuple of strings.
    #[pymethod(Startswith)]
    fn startswith(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        str_starts_ends_with(s, "str.startswith", |hay, prefix| hay.starts_with(prefix), args, vm)
    }

    /// Implements Python's `str.endswith(suffix, start?, end?)` method.
    ///
    /// Returns True if the string ends with the suffix, otherwise returns False.
    /// The suffix argument can be a string or a tuple of strings.
    #[pymethod(Endswith)]
    fn endswith(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        str_starts_ends_with(s, "str.endswith", |hay, suffix| hay.ends_with(suffix), args, vm)
    }

    /// Implements Python's `str.strip(chars?)` method.
    ///
    /// Returns a copy of the string with leading and trailing characters removed.
    /// If chars is not specified, whitespace characters are removed.
    #[pymethod(Strip)]
    fn strip(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let chars = parse_strip_arg("str.strip", args, vm)?;
        let s = s.as_str(vm);
        let result = match &chars {
            Some(c) => s.trim_matches(|ch| c.contains(ch)).to_owned(),
            None => s.trim_matches(is_space).to_owned(),
        };
        Ok(Value::from_str(result, vm.heap))
    }

    /// Implements Python's `str.lstrip(chars?)` method.
    ///
    /// Returns a copy of the string with leading characters removed.
    #[pymethod(Lstrip)]
    fn lstrip(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let chars = parse_strip_arg("str.lstrip", args, vm)?;
        let s = s.as_str(vm);
        let result = match &chars {
            Some(c) => s.trim_start_matches(|ch| c.contains(ch)).to_owned(),
            None => s.trim_start_matches(is_space).to_owned(),
        };
        Ok(Value::from_str(result, vm.heap))
    }

    /// Implements Python's `str.rstrip(chars?)` method.
    ///
    /// Returns a copy of the string with trailing characters removed.
    #[pymethod(Rstrip)]
    fn rstrip(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let chars = parse_strip_arg("str.rstrip", args, vm)?;
        let s = s.as_str(vm);
        let result = match &chars {
            Some(c) => s.trim_end_matches(|ch| c.contains(ch)).to_owned(),
            None => s.trim_end_matches(is_space).to_owned(),
        };
        Ok(Value::from_str(result, vm.heap))
    }

    /// Implements Python's `str.removeprefix(prefix)` method.
    ///
    /// If the string starts with the prefix string, return string[len(prefix):].
    /// Otherwise, return a copy of the original string.
    #[pymethod(Removeprefix)]
    fn removeprefix(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let prefix_value = args.get_one_arg("str.removeprefix", vm.heap)?;
        defer_drop!(prefix_value, vm);
        let prefix = extract_string_arg(prefix_value, vm)?;

        let s = s.as_str(vm);
        let result = s.strip_prefix(&prefix).unwrap_or(s).to_owned();
        Ok(Value::from_str(result, vm.heap))
    }

    /// Implements Python's `str.removesuffix(suffix)` method.
    ///
    /// If the string ends with the suffix string, return string[:-len(suffix)].
    /// Otherwise, return a copy of the original string.
    #[pymethod(Removesuffix)]
    fn removesuffix(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let suffix_value = args.get_one_arg("str.removesuffix", vm.heap)?;
        defer_drop!(suffix_value, vm);
        let suffix = extract_string_arg(suffix_value, vm)?;

        let s = s.as_str(vm);
        let result = s.strip_suffix(&suffix).unwrap_or(s).to_owned();
        Ok(Value::from_str(result, vm.heap))
    }

    /// Implements Python's `str.split(sep?, maxsplit?)` method.
    ///
    /// Returns a list of the words in the string, using sep as the delimiter string.
    #[pymethod(Split)]
    fn split(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let SplitArgs { sep, maxsplit } = SplitArgs::from_args(args, vm)?;
        let (sep, maxsplit) = coerce_split_args(sep, maxsplit, vm)?;
        // Guarded before the subject borrow, so a limit error mid-loop releases the pieces built so far.
        let mut items_guard = DropGuard::new(Vec::new(), vm);
        let (list_items, vm) = items_guard.as_parts_mut();
        let s = s.as_str(vm);

        let parts: Vec<&str> = match &sep {
            Some(sep) => {
                // Empty separator raises ValueError
                if sep.is_empty() {
                    return Err(ExcType::value_error_empty_separator());
                }
                if maxsplit < 0 {
                    collect_checked(s.split(sep.as_str()), vm.heap.tracker())?
                } else {
                    // Safe cast: we've checked maxsplit >= 0
                    let max = usize::try_from(maxsplit).unwrap_or(usize::MAX);
                    collect_checked(s.splitn(max.saturating_add(1), sep.as_str()), vm.heap.tracker())?
                }
            }
            None => {
                // Split on whitespace, filtering empty strings
                if maxsplit < 0 {
                    collect_checked(s.split(is_space).filter(|part| !part.is_empty()), vm.heap.tracker())?
                } else {
                    // Safe cast: we've checked maxsplit >= 0
                    let max = usize::try_from(maxsplit).unwrap_or(usize::MAX);
                    split_whitespace_n(s, max, vm.heap.tracker())?
                }
            }
        };

        // Convert to list of strings (using interned empty string when applicable)
        vm.heap
            .tracker()
            .check_allocation(parts.len().saturating_mul(VALUE_SIZE))?;
        // `with_capacity` allocates directly; `reserve` on the empty guarded `Vec` takes the grow path.
        *list_items = Vec::with_capacity(parts.len());
        for (i, part) in parts.into_iter().enumerate() {
            vm.heap.tracker().check_memory_time_every(i)?;
            list_items.push(Value::from_str(part, vm.heap));
        }

        let (list_items, vm) = items_guard.into_parts();
        Ok(List::allocate(list_items, vm.heap))
    }

    /// Implements Python's `str.rsplit(sep?, maxsplit?)` method.
    ///
    /// Returns a list of the words in the string, using sep as the delimiter string,
    /// splitting from the right.
    #[pymethod(Rsplit)]
    fn rsplit(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let RsplitArgs { sep, maxsplit } = RsplitArgs::from_args(args, vm)?;
        let (sep, maxsplit) = coerce_split_args(sep, maxsplit, vm)?;
        // Guarded before the subject borrow, so a limit error mid-loop releases the pieces built so far.
        let mut items_guard = DropGuard::new(Vec::new(), vm);
        let (list_items, vm) = items_guard.as_parts_mut();
        let s = s.as_str(vm);

        let parts: Vec<&str> = match &sep {
            Some(sep) => {
                // Empty separator raises ValueError
                if sep.is_empty() {
                    return Err(ExcType::value_error_empty_separator());
                }
                if maxsplit < 0 {
                    let mut parts = collect_checked(s.rsplit(sep.as_str()), vm.heap.tracker())?;
                    parts.reverse();
                    parts
                } else {
                    // Safe cast: we've checked maxsplit >= 0
                    let max = usize::try_from(maxsplit).unwrap_or(usize::MAX);
                    let mut parts = collect_checked(s.rsplitn(max.saturating_add(1), sep.as_str()), vm.heap.tracker())?;
                    parts.reverse();
                    parts
                }
            }
            None => {
                // Split on whitespace from right
                if maxsplit < 0 {
                    collect_checked(s.split(is_space).filter(|part| !part.is_empty()), vm.heap.tracker())?
                } else {
                    // Safe cast: we've checked maxsplit >= 0
                    let max = usize::try_from(maxsplit).unwrap_or(usize::MAX);
                    rsplit_whitespace_n(s, max, vm.heap.tracker())?
                }
            }
        };

        // Convert to list of strings (using interned empty string when applicable)
        vm.heap
            .tracker()
            .check_allocation(parts.len().saturating_mul(VALUE_SIZE))?;
        // `with_capacity` allocates directly; `reserve` on the empty guarded `Vec` takes the grow path.
        *list_items = Vec::with_capacity(parts.len());
        for (i, part) in parts.into_iter().enumerate() {
            vm.heap.tracker().check_memory_time_every(i)?;
            list_items.push(Value::from_str(part, vm.heap));
        }

        let (list_items, vm) = items_guard.into_parts();
        Ok(List::allocate(list_items, vm.heap))
    }

    /// Implements Python's `str.splitlines(keepends?)` method.
    ///
    /// Returns a list of the lines in the string, breaking at line boundaries.
    /// Accepts keepends as either positional or keyword argument.
    #[pymethod(Splitlines)]
    fn splitlines(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        // Skip ordinary bytes with one lookup; Unicode boundaries start with 0xc2 or 0xe2.
        const LINE_BOUNDARY_START: [bool; 256] = {
            let mut table = [false; 256];
            let starts = b"\n\r\x0b\x0c\x1c\x1d\x1e\xc2\xe2";
            let mut i = 0;
            while i < starts.len() {
                table[starts[i] as usize] = true;
                i += 1;
            }
            table
        };

        let keepends = parse_splitlines_args(args, vm)?;
        // Guarded before the subject borrow, so a limit error mid-loop releases the lines built so far.
        let mut lines_guard = DropGuard::new(Vec::new(), vm);
        let (lines, vm) = lines_guard.as_parts_mut();
        let s = s.as_str(vm);

        let mut start = 0;
        let bytes = s.as_bytes();
        let len = bytes.len();

        while start < len {
            vm.heap.tracker().check_memory_time_every(lines.len())?;

            // Find the next line ending
            let mut end = start;
            let mut line_end = start;

            while end < len {
                end += bytes[end..]
                    .iter()
                    .position(|b| LINE_BOUNDARY_START[usize::from(*b)])
                    .unwrap_or(len - end);
                if end == len {
                    line_end = end;
                    break;
                }
                // Match CPython's line boundaries as complete UTF-8 sequences.
                let boundary_len = match bytes[end] {
                    b'\r' if bytes.get(end + 1) == Some(&b'\n') => 2,
                    b'\n' | b'\r' | b'\x0b' | b'\x0c' | b'\x1c'..=b'\x1e' => 1,
                    0xc2 if bytes.get(end + 1) == Some(&0x85) => 2, // U+0085 NEXT LINE
                    0xe2 if matches!(bytes.get(end + 1..end + 3), Some([0x80, 0xa8 | 0xa9])) => 3,
                    _ => 0,
                };
                if boundary_len > 0 {
                    line_end = end;
                    end += boundary_len;
                    break;
                }
                end += 1;
                line_end = end;
            }

            let line = if keepends { &s[start..end] } else { &s[start..line_end] };

            // Empty and short lines cost no heap entry, so the per-item poll alone
            // cannot stop the buffer's own doubling crossing the hard limit.
            vm.heap
                .tracker()
                .check_growth(lines.len(), lines.capacity(), VALUE_SIZE)?;
            lines.push(Value::from_str(line, vm.heap));

            start = end;
        }

        let (lines, vm) = lines_guard.into_parts();
        Ok(List::allocate(lines, vm.heap))
    }

    /// Implements Python's `str.partition(sep)` method.
    ///
    /// Splits the string at the first occurrence of sep, and returns a 3-tuple
    /// containing the part before the separator, the separator itself, and the part after.
    #[pymethod(Partition)]
    fn partition(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let sep_value = args.get_one_arg("str.partition", vm.heap)?;
        defer_drop!(sep_value, vm);
        let sep = extract_string_arg(sep_value, vm)?;

        if sep.is_empty() {
            return Err(ExcType::value_error_empty_separator());
        }

        let s = s.as_str(vm);
        let (before, sep_found, after) = match s.find(&sep) {
            Some(pos) => (&s[..pos], &sep[..], &s[pos + sep.len()..]),
            None => (s, "", ""),
        };

        let before_val = Value::from_str(before, vm.heap);
        let sep_val = Value::from_str(sep_found, vm.heap);
        let after_val = Value::from_str(after, vm.heap);

        Ok(Tuple::three([before_val, sep_val, after_val], vm.heap))
    }

    /// Implements Python's `str.rpartition(sep)` method.
    ///
    /// Splits the string at the last occurrence of sep, and returns a 3-tuple
    /// containing the part before the separator, the separator itself, and the part after.
    #[pymethod(Rpartition)]
    fn rpartition(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let sep_value = args.get_one_arg("str.rpartition", vm.heap)?;
        defer_drop!(sep_value, vm);
        let sep = extract_string_arg(sep_value, vm)?;

        if sep.is_empty() {
            return Err(ExcType::value_error_empty_separator());
        }

        let s = s.as_str(vm);
        let (before, sep_found, after) = match s.rfind(&sep) {
            Some(pos) => (&s[..pos], &sep[..], &s[pos + sep.len()..]),
            None => ("", "", s),
        };

        let before_val = Value::from_str(before, vm.heap);
        let sep_val = Value::from_str(sep_found, vm.heap);
        let after_val = Value::from_str(after, vm.heap);

        Ok(Tuple::three([before_val, sep_val, after_val], vm.heap))
    }

    /// Implements Python's `str.replace(old, new, count?)` method.
    ///
    /// Returns a copy with all occurrences of substring old replaced by new.
    /// If count is given, only the first count occurrences are replaced.
    #[pymethod(Replace)]
    fn replace(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let ReplaceArgs { old, new, count } = ReplaceArgs::from_args(args, vm)?;
        defer_drop!(old, vm);
        defer_drop!(new, vm);
        let old = old.as_str(vm);
        let new = new.as_str(vm);
        let s = s.as_str(vm);
        let count = count.0;

        check_replace_size(s.len(), old.len(), new.len(), count, vm.heap.tracker())?;

        let result = if count < 0 {
            s.replace(old, new)
        } else {
            // Safe cast: we've checked count >= 0
            let n = usize::try_from(count).unwrap_or(usize::MAX);
            s.replacen(old, new, n)
        };

        Ok(Value::from_str(result, vm.heap))
    }

    /// Implements Python's `str.center(width, fillchar?)` method.
    ///
    /// Returns centered in a string of length width. Padding is done using the
    /// specified fill character (default is a space).
    #[pymethod(Center)]
    fn center(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (width, fillchar) = parse_justify_args("str.center", args, vm)?;
        let s = s.as_str(vm);
        let len = bytecount::num_chars(s.as_bytes());

        if width <= len {
            Ok(Value::from_str(s, vm.heap))
        } else {
            // Exact byte capacity: the original string (`s.len()` bytes, possibly
            // multibyte) plus `pad` fillchars of `fillchar.len_utf8()` bytes each.
            // `width * fillchar.len_utf8()` would mis-charge the `s`-slot bytes.
            let total_pad = width - len;
            let capacity = s.len().saturating_add(total_pad.saturating_mul(fillchar.len_utf8()));
            let mut builder = StringBuilder::with_capacity(capacity, vm.heap.tracker())?;
            // CPython puts the odd fill unit on the left only when `width` is also odd.
            let left_pad = total_pad / 2 + (total_pad & width & 1);
            let right_pad = total_pad - left_pad;
            for _ in 0..left_pad {
                builder.push(fillchar)?;
            }
            builder.push_str(s)?;
            for _ in 0..right_pad {
                builder.push(fillchar)?;
            }
            builder.finish(vm.heap)
        }
    }

    /// Implements Python's `str.ljust(width, fillchar?)` method.
    ///
    /// Returns left-justified in a string of length width.
    #[pymethod(Ljust)]
    fn ljust(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (width, fillchar) = parse_justify_args("str.ljust", args, vm)?;
        let s = s.as_str(vm);
        let len = bytecount::num_chars(s.as_bytes());

        if width <= len {
            Ok(Value::from_str(s, vm.heap))
        } else {
            let pad = width - len;
            let capacity = s.len().saturating_add(pad.saturating_mul(fillchar.len_utf8()));
            let mut builder = StringBuilder::with_capacity(capacity, vm.heap.tracker())?;
            builder.push_str(s)?;
            for _ in 0..pad {
                builder.push(fillchar)?;
            }
            builder.finish(vm.heap)
        }
    }

    /// Implements Python's `str.rjust(width, fillchar?)` method.
    ///
    /// Returns right-justified in a string of length width.
    #[pymethod(Rjust)]
    fn rjust(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (width, fillchar) = parse_justify_args("str.rjust", args, vm)?;
        let s = s.as_str(vm);
        let len = bytecount::num_chars(s.as_bytes());

        if width <= len {
            Ok(Value::from_str(s, vm.heap))
        } else {
            let pad = width - len;
            let capacity = s.len().saturating_add(pad.saturating_mul(fillchar.len_utf8()));
            let mut builder = StringBuilder::with_capacity(capacity, vm.heap.tracker())?;
            for _ in 0..pad {
                builder.push(fillchar)?;
            }
            builder.push_str(s)?;
            builder.finish(vm.heap)
        }
    }

    /// Implements Python's `str.zfill(width)` method.
    ///
    /// Returns a copy of the string left filled with ASCII '0' digits to make a
    /// string of length width. A sign prefix is handled correctly.
    #[pymethod(Zfill)]
    fn zfill(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let width_value = args.get_one_arg("str.zfill", vm.heap)?;
        defer_drop!(width_value, vm);
        let width_i64 = extract_int_arg(width_value, vm)?;

        // Safe cast: treat negative as 0, saturate large positive values
        let width = if width_i64 < 0 {
            0
        } else {
            usize::try_from(width_i64).unwrap_or(usize::MAX)
        };
        let s = s.as_str(vm);
        let len = bytecount::num_chars(s.as_bytes());

        if width <= len {
            Ok(Value::from_str(s, vm.heap))
        } else {
            // Exact byte capacity: zfill pads with ASCII '0' (1 byte each), so the
            // result is `s.len() + pad` bytes — `s.len()` (possibly multibyte)
            // rather than `width` (character count).
            let pad = width - len;
            let capacity = s.len().saturating_add(pad);
            let mut builder = StringBuilder::with_capacity(capacity, vm.heap.tracker())?;
            let mut chars = s.chars();
            let first = chars.next();

            if matches!(first, Some('+' | '-')) {
                builder.push(first.unwrap())?;
                for _ in 0..pad {
                    builder.push('0')?;
                }
                for c in chars {
                    builder.push(c)?;
                }
            } else {
                for _ in 0..pad {
                    builder.push('0')?;
                }
                builder.push_str(s)?;
            }
            builder.finish(vm.heap)
        }
    }

    /// Implements Python's `str.expandtabs(tabsize=8)` method.
    ///
    /// Returns a copy of the string where all tab characters are replaced by one or
    /// more spaces, depending on the current column and the given tab size.
    #[pymethod(Expandtabs)]
    fn expandtabs(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let ExpandtabsArgs { tabsize } = ExpandtabsArgs::from_args(args, vm)?;

        let tabsize = match tabsize {
            None => 8,
            Some(val) => {
                // `defer_drop!` rather than a trailing `drop_with`: the conversion
                // raises for anything outside C `int`, and that `?` would otherwise
                // leave `val`'s reference behind.
                defer_drop!(val, vm);
                // A negative tabsize expands to nothing, as CPython's `<= 0` test does.
                usize::try_from(extract_c_int_arg(val, vm)?).unwrap_or(0)
            }
        };

        let s = s.as_str(vm);
        // `tabsize` is bounded by C `int` above, but a tab still amplifies into
        // `tabsize` bytes and the result size is not known up front, so use the
        // unbounded builder — its 2× growth policy rejects the build at the first
        // push that would exceed the memory limit, capping wasted intermediate
        // allocation to `O(limit)`.
        let mut builder = StringBuilder::new(vm.heap.tracker());
        let mut column = 0;

        for c in s.chars() {
            if c == '\t' {
                if tabsize > 0 {
                    let spaces = tabsize - (column % tabsize);
                    for _ in 0..spaces {
                        builder.push(' ')?;
                    }
                    column += spaces;
                }
            } else {
                builder.push(c)?;
                if c == '\n' || c == '\r' {
                    column = 0;
                } else {
                    column += 1;
                }
            }
        }

        builder.finish(vm.heap)
    }

    #[pymethod(Format)]
    fn format(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let template = match copy_format_template(s.as_str(vm), vm.heap.tracker()) {
            Ok(template) => template,
            Err(error) => {
                args.drop_with(vm);
                return Err(error);
            }
        };
        str_format(&template, args, vm)
    }

    #[pymethod(FormatMap)]
    fn format_map(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let args = args.reject_kwargs("str.format_map", vm.heap)?;
        let mapping = args.get_one_arg("str.format_map", vm.heap)?;
        defer_drop!(mapping, vm);
        let template = copy_format_template(s.as_str(vm), vm.heap.tracker())?;
        str_format_map(&template, mapping, vm)
    }

    /// Implements Python's `str.encode(encoding='utf-8', errors='strict')` method.
    ///
    /// Returns an encoded version of the string as a bytes object. Encoding-name
    /// resolution and the codec implementations live in [`crate::codecs`]. Like CPython, the error handler name
    /// is only looked up (and validated) when an actual encoding error occurs —
    /// `'hello'.encode('ascii', 'bogus')` succeeds because there's nothing for
    /// the handler to do.
    #[pymethod(Encode)]
    fn encode(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let EncodeArgs { encoding, errors } = EncodeArgs::from_args(args, vm)?;
        defer_drop!(encoding, vm);
        defer_drop!(errors, vm);
        let encoding = encoding.as_ref().map_or("utf-8", |e| e.as_str(vm));
        let errors = errors.as_ref().map_or("strict", |e| e.as_str(vm));

        let codec = Codec::find(encoding).ok_or_else(|| ExcType::lookup_error_unknown_encoding(encoding))?;
        let bytes = codec.encode(s.as_str(vm), errors, vm.heap.tracker())?;
        Ok(Bytes::allocate(bytes, vm.heap))
    }

    #[pymethod(Isidentifier)]
    fn isidentifier(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.isidentifier", vm.heap)?;
        Ok(Value::Bool(str_isidentifier(s.as_str(vm))))
    }

    #[pymethod(Istitle)]
    fn istitle(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.istitle", vm.heap)?;
        let s = s.as_str(vm);
        if s.is_empty() {
            return Ok(Value::Bool(false));
        }

        let mut prev_cased = false;
        let mut has_cased = false;

        for c in s.chars() {
            let record = type_record(c);
            if record.is_upper() || record.is_title() {
                // Uppercase or titlecase must follow uncased
                if prev_cased {
                    return Ok(Value::Bool(false));
                }
                prev_cased = true;
                has_cased = true;
            } else if record.is_lower() {
                // Lowercase must follow cased
                if !prev_cased {
                    return Ok(Value::Bool(false));
                }
                prev_cased = true;
                has_cased = true;
            } else {
                // Uncased character
                prev_cased = false;
            }
        }

        Ok(Value::Bool(has_cased))
    }

    #[pymethod(Isprintable)]
    fn isprintable(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("str.isprintable", vm.heap)?;
        Ok(Value::Bool(s.as_str(vm).chars().all(|c| type_record(c).is_printable())))
    }

    #[pymethod(Join)]
    fn join(s: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let iterable = args.get_one_arg("str.join", vm.heap)?;
        str_join(s, iterable, vm)
    }
}

/// Joins an iterable of strings with the separator, rejecting non-string elements.
fn str_join<'h>(separator: &PyStr<'h>, iterable: Value, vm: &mut VM<'h>) -> RunResult<Value> {
    // Checked up front: a user `__iter__` can raise anything, and rewriting that
    // as "can only join an iterable" would hide it, resource errors included.
    if !iterable.py_is_iterable(vm) {
        iterable.drop_with(vm);
        return Err(ExcType::type_error_join_not_iterable());
    }
    let iter = iterable.into_py_iter(vm)?.require_synchronous(vm)?;
    defer_drop!(iter, vm);
    let mut iter = iter.read(vm);

    // Build result string, tracking index for error messages
    let mut result = String::new();
    let mut index = 0usize;
    let mut char_len = Some(0);

    while let Some(item) = iter.py_next(vm)? {
        defer_drop!(item, vm);
        if index > 0 {
            result.push_str(separator.as_str(vm));
            char_len = char_len.and_then(|len| separator.known_char_len(vm).map(|count| len + count));
        }

        if let Some(text) = PyStr::from_value(item, vm) {
            result.push_str(text.as_str(vm));
            // Counts cannot exceed the byte length of the successfully appended text.
            char_len = char_len.and_then(|len| text.known_char_len(vm).map(|count| len + count));
        } else {
            let t = item.py_type_name(vm);
            return Err(ExcType::type_error_join_item(index, &t));
        }
        index += 1;
    }

    match char_len {
        Some(char_len) if result.len() > 15 => Ok(Value::allocate(
            HeapStr::with_char_len(result.into_boxed_str(), char_len),
            vm.heap,
        )),
        _ => Ok(Value::from_str(result, vm.heap)),
    }
}

// =============================================================================
// Predicate methods (no arguments, return bool)
// =============================================================================

/// Whether `s` is non-empty and every character's record satisfies `pred`, the shape shared by
/// the `is*` predicates.
fn all_chars(s: &str, pred: fn(&TypeRecord) -> bool) -> bool {
    !s.is_empty() && s.chars().all(|c| pred(type_record(c)))
}

// =============================================================================
// Search methods
// =============================================================================

/// Shared implementation of `str.startswith`/`str.endswith`.
///
/// Unbounded checks compare UTF-8 directly; bounded checks reuse cached character offsets.
/// Convert bounds before validating affixes, matching CPython's exception order.
/// Tuple validation is lazy: a match skips later invalid items. Affixes are borrowed.
fn str_starts_ends_with<'h>(
    s: &PyStr<'h>,
    method: &'static str,
    matcher: impl Fn(&str, &str) -> bool,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<Value> {
    let pos = args.into_pos_only(method, vm.heap)?;
    defer_drop!(pos, vm);
    let [affix, rest @ ..] = pos.as_slice() else {
        return Err(ExcType::type_error_at_least(method, 1, 0));
    };
    if rest.len() > 2 {
        return Err(ExcType::type_error_at_most(method, 3, pos.len()));
    }
    let Some((start, end)) = string_search_range(s, rest, vm)? else {
        // `start` past `end` matches nothing, but each affix is still type-checked
        return Ok(Value::Bool(affix_matches(affix, "", method, |_, _| false, vm)?));
    };
    let text = s.as_str(vm);
    let (start, end) = s.byte_range(start, end, vm)?;
    Ok(Value::Bool(affix_matches(
        affix,
        &text[start.byte..end],
        method,
        matcher,
        vm,
    )?))
}

/// Tests `matcher(slice, affix)` (`str::starts_with` or `str::ends_with`) against
/// the affix argument, validating it in the process — see [`str_starts_ends_with`].
///
/// Tuple elements are checked in CPython order: a matching element returns
/// `Ok(true)` before later elements are type-checked; the first non-str element
/// reached raises `tuple for {method} must only contain str, not {type}`.
fn affix_matches(
    affix: &Value,
    slice: &str,
    method: &'static str,
    matcher: impl Fn(&str, &str) -> bool,
    vm: &VM<'_>,
) -> RunResult<bool> {
    // CPython error messages use the bare method name, not "str.startswith".
    let short_method = method.strip_prefix("str.").unwrap_or(method);
    let check = |a: &str| matcher(slice, a);
    if let Some(text) = affix.as_str(vm) {
        return Ok(check(text));
    }

    if let Some(tuple) = affix.get_as::<Tuple>(vm.heap) {
        for item in tuple.as_slice() {
            let Some(text) = item.as_str(vm) else {
                return Err(ExcType::type_error_affix_tuple_item(
                    short_method,
                    "str",
                    &item.py_type_name(vm),
                ));
            };
            if check(text) {
                return Ok(true);
            }
        }
        return Ok(false);
    }

    Err(ExcType::type_error_affix_arg(
        short_method,
        "str",
        &affix.py_type_name(vm),
    ))
}

/// Parses arguments for search methods (find, rfind, index, rindex, count).
///
/// Returns the substring and the `(start, end)` character range to search, or
/// `None` for a `start` past `end`, where nothing is found (see [`search_range`]).
fn parse_search_args<'h>(
    method: &str,
    s: &PyStr<'h>,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<(String, SearchRange)> {
    let pos = args.into_pos_only(method, vm.heap)?;
    defer_drop!(pos, vm);
    match pos.as_slice() {
        [sub_value, bounds @ ..] if bounds.len() <= 2 => {
            let sub = extract_string_arg(sub_value, vm)?;
            let range = string_search_range(s, bounds, vm)?;
            Ok((sub, range))
        }
        [] => Err(ExcType::type_error_at_least(method, 1, 0)),
        _ => Err(ExcType::type_error_at_most(method, 3, pos.len())),
    }
}

/// Normalizes explicit character bounds; entirely omitted/`None` bounds return `(0, usize::MAX)`.
/// Offset conversion treats that sentinel as the original UTF-8 without counting characters.
fn string_search_range<'h>(s: &PyStr<'h>, bounds: &[Value], vm: &mut VM<'h>) -> RunResult<SearchRange> {
    if bounds.iter().all(|bound| matches!(bound, Value::None)) {
        return Ok(Some((0, usize::MAX)));
    }
    let length = s.checked_char_len(vm)?;
    search_range(bounds.first(), bounds.get(1), length, vm)
}

/// Extracts a string from a Value, returning an error if not a string.
fn extract_string_arg(value: &Value, vm: &mut VM<'_>) -> RunResult<String> {
    value
        .as_str(vm)
        .map(str::to_owned)
        .ok_or_else(|| ExcType::type_error("expected str"))
}

/// Extracts an integer from a Value, returning an error if not an integer.
///
/// Delegates rather than re-matching: [`Value::as_int`] is the one place that
/// knows about `LongInt` and a user `__index__`, and its wording is CPython's
/// (`'str' object cannot be interpreted as an integer`, `Python int too large
/// to convert to C ssize_t`) where the hand-rolled version here was not.
fn extract_int_arg(value: &Value, vm: &mut VM<'_>) -> RunResult<i64> {
    value.as_int(vm)
}

/// Extracts a C `int`-bounded integer, as CPython's clinic `int` converter does.
///
/// Distinct from [`extract_int_arg`], which is `ssize_t`-bounded: `str.expandtabs`
/// declares `tabsize` as a C `int`, so `2**31` is an `OverflowError` there while
/// an `ssize_t` argument still accepts it. Rejecting up front also keeps a large
/// `tabsize` from reaching the space-building loop, where each tab amplifies into
/// `tabsize` bytes.
fn extract_c_int_arg(value: &Value, vm: &mut VM<'_>) -> RunResult<i32> {
    let as_i64 = value.as_int_with_overflow(vm, ExcType::overflow_c_int)?;
    i32::try_from(as_i64).map_err(|_| ExcType::overflow_c_int())
}

// =============================================================================
// Strip/trim methods
// =============================================================================

/// Parses the optional chars argument for strip methods.
///
/// Accepts None as a value meaning "use default whitespace stripping".
fn parse_strip_arg(method: &str, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Option<String>> {
    let value = args.get_zero_one_arg(method, vm.heap)?;
    match value {
        None => Ok(None),
        Some(Value::None) => Ok(None), // Explicit None means default whitespace
        Some(v) => {
            defer_drop!(v, vm);
            let result = extract_string_arg(v, vm)?;
            Ok(Some(result))
        }
    }
}

// =============================================================================
// Split methods
// =============================================================================

/// Coerces extracted `sep` / `maxsplit` `Value`s into the runtime shape used
/// by the actual `split`/`rsplit` implementations.
///
/// `sep = None` is documented as "split on whitespace", so it is mapped to
/// `Option::None`; any other value is run through `extract_string_arg`.
/// `maxsplit` is always coerced to `i64` via `extract_int_arg`. Each argument
/// is dropped on every path so refcounts stay balanced.
fn coerce_split_args(sep: Value, maxsplit: Value, vm: &mut VM<'_>) -> RunResult<(Option<String>, i64)> {
    defer_drop!(sep, vm);
    defer_drop!(maxsplit, vm);
    let sep = match sep {
        Value::None => None,
        _ => Some(
            sep.as_str(vm)
                .ok_or_else(|| ExcType::type_error(format!("must be str or None, not {}", sep.py_type_name(vm))))?
                .to_owned(),
        ),
    };
    let maxsplit = extract_int_arg(maxsplit, vm)?;
    Ok((sep, maxsplit))
}

/// Argument shape for `str.split(sep=None, maxsplit=-1)`.
#[derive(FromArgs)]
#[from_args(name = "split")]
struct SplitArgs {
    #[from_args(default = Value::None)]
    sep: Value,
    #[from_args(default = Value::Int(-1))]
    maxsplit: Value,
}

/// Argument shape for `str.rsplit(sep=None, maxsplit=-1)`.
#[derive(FromArgs)]
#[from_args(name = "rsplit")]
struct RsplitArgs {
    #[from_args(default = Value::None)]
    sep: Value,
    #[from_args(default = Value::Int(-1))]
    maxsplit: Value,
}

/// Split string on whitespace, returning at most `maxsplit + 1` parts.
fn split_whitespace_n<'a>(
    s: &'a str,
    maxsplit: usize,
    tracker: &ResourceTracker,
) -> Result<Vec<&'a str>, ResourceError> {
    let mut parts = Vec::new();
    let mut remaining = s.trim_start_matches(is_space);
    let mut count = 0;

    while !remaining.is_empty() && count < maxsplit {
        if let Some(end) = remaining.find(is_space) {
            push_checked(&mut parts, &remaining[..end], tracker)?;
            remaining = remaining[end..].trim_start_matches(is_space);
            count += 1;
        } else {
            break;
        }
    }

    if !remaining.is_empty() {
        push_checked(&mut parts, remaining, tracker)?;
    }

    Ok(parts)
}

/// Split string on whitespace from the right, returning at most `maxsplit + 1` parts.
fn rsplit_whitespace_n<'a>(
    s: &'a str,
    maxsplit: usize,
    tracker: &ResourceTracker,
) -> Result<Vec<&'a str>, ResourceError> {
    let mut parts = Vec::new();
    let mut remaining = s.trim_end_matches(is_space);
    let mut count = 0;

    while !remaining.is_empty() && count < maxsplit {
        if let Some(start) = remaining.rfind(is_space) {
            let ws_len = remaining[start..].chars().next().unwrap().len_utf8();
            push_checked(&mut parts, &remaining[start + ws_len..], tracker)?;
            remaining = remaining[..start].trim_end_matches(is_space);
            count += 1;
        } else {
            break;
        }
    }

    if !remaining.is_empty() {
        push_checked(&mut parts, remaining, tracker)?;
    }

    parts.reverse();
    Ok(parts)
}

/// Parses arguments for splitlines method.
///
/// Supports both positional and keyword arguments for keepends.
fn parse_splitlines_args(args: ArgValues, vm: &mut VM<'_>) -> RunResult<bool> {
    let SplitlinesArgs { keepends } = SplitlinesArgs::from_args(args, vm)?;
    let result = keepends.as_ref().is_some_and(value_is_truthy);
    keepends.drop_with(vm.heap);
    Ok(result)
}

/// Argument shape for `str.splitlines(keepends=False)`. CPython evaluates
/// `keepends` for truthiness rather than strict-typing, so the field stays as
/// a raw `Value` for `value_is_truthy` to inspect.
#[derive(FromArgs)]
#[from_args(name = "splitlines", at_most_total)]
struct SplitlinesArgs {
    #[from_args(default)]
    keepends: Option<Value>,
}

/// Checks if a value is truthy for bool conversion.
fn value_is_truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Int(i) => *i != 0,
        Value::None => false,
        _ => true, // Most other values are truthy
    }
}

// =============================================================================
// Replace/modify methods
// =============================================================================

/// Wrapper for `count` in `str.replace`: converts an index integer without
/// `_PyArg_BadArgument` wording (`EXPECTED_TYPE_NAME = None`), preserving
/// CPython's `'str' object cannot be interpreted as an integer`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReplaceCount(i64);

impl FromValue for ReplaceCount {
    const EXPECTED_TYPE_NAME: Option<&'static str> = None;

    #[inline]
    fn from_value(value: Value, vm: &mut VM<'_>) -> Result<Self, FromValueFail> {
        let result = value.as_int(vm);
        value.drop_with(vm);
        result.map(Self).map_err(FromValueFail::Raise)
    }
}

/// Argument shape for `str.replace(old, new, count=-1)`.
///
/// `old` and `new` are positional-only at the C level — passing them as
/// kwargs produces CPython's "takes at least 2 positional arguments"
/// error, which the macro derives from the required pos-only count.
/// Python 3.13 promoted `count` from positional-only to
/// positional-or-keyword, hence the un-annotated default.
#[derive(FromArgs)]
#[from_args(name = "replace", bad_arg)]
struct ReplaceArgs {
    #[from_args(pos_only)]
    old: StrArg,
    #[from_args(pos_only)]
    new: StrArg,
    #[from_args(default = ReplaceCount(-1))]
    count: ReplaceCount,
}

/// Parses arguments for justify methods (center, ljust, rjust).
fn parse_justify_args(method: &str, args: ArgValues, vm: &mut VM<'_>) -> RunResult<(usize, char)> {
    let pos = args.into_pos_only(method, vm.heap)?;
    defer_drop!(pos, vm);

    match pos.as_slice() {
        [width_value] => {
            let w = extract_int_arg(width_value, vm)?;
            let width = if w < 0 {
                0
            } else {
                usize::try_from(w).unwrap_or(usize::MAX)
            };
            Ok((width, ' '))
        }
        [width_value, fillchar_value] => {
            let w = extract_int_arg(width_value, vm)?;
            let width = if w < 0 {
                0
            } else {
                usize::try_from(w).unwrap_or(usize::MAX)
            };
            let fill_str = extract_string_arg(fillchar_value, vm)?;
            if bytecount::num_chars(fill_str.as_bytes()) != 1 {
                return Err(ExcType::type_error_fillchar_must_be_single_char());
            }
            Ok((width, fill_str.chars().next().unwrap()))
        }
        [] => Err(ExcType::type_error_at_least(method, 1, 0)),
        _ => Err(ExcType::type_error_at_most(method, 2, pos.len())),
    }
}

/// Argument shape for `str.expandtabs(tabsize=8)`. `tabsize` is `Option<Value>`
/// so callers can distinguish "absent" (default 8) from any explicit value
/// without forcing the macro into a type-checked default.
#[derive(FromArgs)]
#[from_args(name = "expandtabs", at_most_total)]
struct ExpandtabsArgs {
    #[from_args(default)]
    tabsize: Option<Value>,
}

/// Argument shape for `str.encode(encoding='utf-8', errors='strict')`.
///
/// `bad_arg_named` opts in to CPython's `_PyArg_BadArgument` named wording
/// (`encode() argument 'encoding' must be str, not <type>`) so wrong-type
/// errors match the C implementation. Both fields default to `None` (absent)
/// and the implementation supplies `"utf-8"` / `"strict"` after extraction;
/// CPython rejects explicit `None` here with the bad-arg error, which falls
/// out naturally because `Option<StrArg>::from_value` delegates to
/// `StrArg::from_value` and rejects `Value::None`.
#[derive(FromArgs)]
#[from_args(name = "encode", at_most_total, bad_arg_named)]
struct EncodeArgs {
    #[from_args(default)]
    encoding: Option<StrArg>,
    #[from_args(default)]
    errors: Option<StrArg>,
}

/// Implements Python's `str.isidentifier()` predicate: `XID_Start` or `_`, then `XID_Continue`
/// characters; the empty string is not an identifier.
///
/// Keywords are accepted (`'def'` is an identifier), as in CPython; callers needing the keyword
/// distinction (e.g. `collections.namedtuple`) must combine this with a separate keyword check.
pub(crate) fn str_isidentifier(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|first| type_record(first).is_id_start()) && chars.all(|c| type_record(c).is_id_continue())
}

/// Helper for substring containment check in strings.
///
/// Shared by logical string views and concrete heap dispatch.
/// A non-str probe reports its own type, as CPython does.
pub(crate) fn str_contains(container_str: &str, item: &Value, heap: &Heap, interns: &Interns) -> RunResult<bool> {
    if let Some(text) = item.as_str_heap(heap, interns) {
        Ok(container_str.contains(text))
    } else {
        Err(ExcType::type_error(format!(
            "'in <string>' requires string as left operand, not {}",
            item.py_type_name_heap(heap, interns)
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, time::Duration};

    use super::*;
    use crate::{
        builtins::{BuiltinsFunctions, BuiltinsFunctionsExt},
        defer_drop_mut,
        heap::TrackedHeap,
        run::{Program, SessionTables},
    };

    #[test]
    fn string_hashes_and_iterators_agree_across_storage_kinds() {
        let texts = ["", "ascii", "aé🐍b"];
        let mut heap = TrackedHeap::new(16, ResourceTracker::default());
        let mut tables = SessionTables::default();
        let program = Program::for_tests();
        let ids: Vec<_> = {
            let mut interns = crate::intern::CompileInterns::direct(&mut tables.interns);
            texts.iter().map(|text| interns.intern(text)).collect()
        };

        program.with_test_vm(&mut heap, &mut tables, |vm| {
            for (text, id) in texts.into_iter().zip(ids) {
                let values = vec![
                    Value::InternString(id),
                    Value::InlineString(InlineStr::new(text).unwrap()),
                    allocate_string_on_heap(text, vm.heap),
                ];
                defer_drop!(values, vm);
                for value in values {
                    let string = PyStr::from_value(value, vm).unwrap();
                    let expected_hash = Some(hash_python_str(text));
                    assert_eq!(string.py_hash(vm).unwrap(), expected_hash);
                    assert_eq!(value.py_hash(vm).unwrap(), expected_hash);
                    assert!(string.py_is_iterable(vm));
                    if let PyStr::Heap(heap_string) = &string {
                        assert_eq!(heap_string.get(vm.heap).cached_hash.get(), expected_hash);
                        let mut read = crate::py_value::PyValue::from(vm.heap.read(heap_string.id()));
                        assert_eq!(read.py_len(vm).unwrap(), Some(text.chars().count()));
                        assert_eq!(read.py_hash(vm).unwrap(), expected_hash);
                        assert_eq!(read.py_eq_impl(value, vm).unwrap(), Some(true));
                        assert!(!read.py_iadd_impl(&Value::Int(1), vm).unwrap());
                        assert!(read.py_next(vm).is_err());
                        let converted = value.py_value(vm).py_str(vm).unwrap();
                        defer_drop!(converted, vm);
                        assert!(Identity::new(converted) == Identity::new(value));
                    }

                    let iterator = match &string {
                        PyStr::Heap(heap_string) => {
                            crate::py_value::PyValue::from(vm.heap.read(heap_string.id())).py_iter(vm)
                        }
                        _ => string.py_iter(vm),
                    }
                    .unwrap()
                    .require_synchronous(vm)
                    .unwrap();
                    defer_drop_mut!(iterator, vm);
                    let expected_type = if text.is_ascii() {
                        Type::StrAsciiIterator
                    } else {
                        Type::StrIterator
                    };
                    assert_eq!(iterator.py_type(vm), expected_type);
                    let mut actual = String::new();
                    while let Some(character) = iterator.read(vm).py_next(vm).unwrap() {
                        defer_drop!(character, vm);
                        actual.push_str(character.as_str(vm).unwrap());
                    }
                    assert_eq!(actual, text);
                }
            }
        });
    }

    #[test]
    fn string_fragments_across_storage_boundary() {
        let mut heap = TrackedHeap::new(16, ResourceTracker::default());
        let mut tables = SessionTables::default();
        let program = Program::for_tests();
        program.with_test_vm(&mut heap, &mut tables, |vm| {
            for (fragments, expected) in [
                (["abcdefghijklm", "é", "", ""], "abcdefghijklmé"),
                (["abcdefghijklm", "é", "x", ""], "abcdefghijklméx"),
                (["abcdefghijklmnop", "é", "x", "y"], "abcdefghijklmnopéxy"),
            ] {
                let mut fragments = fragments.into_iter();
                let value = Value::from_str_fragments(&mut fragments, None, vm.heap).unwrap();
                defer_drop!(value, vm);
                assert_eq!(
                    matches!(value, Value::InlineString(_)),
                    expected.len() <= InlineStr::CAPACITY
                );
                assert_eq!(value.as_str(vm).unwrap(), expected);
            }
        });
    }

    #[test]
    fn heap_addition_preserves_metadata_across_storage_kinds() {
        let mut heap = TrackedHeap::new(16, ResourceTracker::default());
        let mut tables = SessionTables::default();
        let program = Program::for_tests();
        program.with_test_vm(&mut heap, &mut tables, |vm| {
            for (left, right, expected) in [
                ("ab", "cd", "abcd"),
                ("é", "ab", "éab"),
                ("abcdefghijklmnop", "q", "abcdefghijklmnopq"),
                ("abcdefghijklmnop", "é", "abcdefghijklmnopé"),
                ("é", "abcdefghijklmnop", "éabcdefghijklmnop"),
            ] {
                let left = allocate_string_on_heap(left, vm.heap);
                defer_drop!(left, vm);
                let right = Value::from_str(right, vm.heap);
                defer_drop!(right, vm);
                let left = PyStr::from_value(left, vm).unwrap();
                let result = left.py_add_impl(right, vm).unwrap().unwrap();
                defer_drop!(result, vm);
                assert_eq!(result.as_str(vm), Some(expected));
                let text = PyStr::from_value(result, vm).unwrap();
                assert_eq!(text.py_len(vm).unwrap(), Some(expected.chars().count()));
                assert_eq!(text.is_ascii(vm), expected.is_ascii());
                assert_eq!(matches!(result, Value::InlineString(_)), expected.len() <= 15);

                let unsupported = left.py_add_impl(&Value::Int(1), vm).unwrap();
                defer_drop!(unsupported, vm);
                assert!(unsupported.is_none());
            }
        });
    }

    #[test]
    fn ascii_search_offsets_cache_the_heap_character_count() {
        let mut heap = TrackedHeap::new(16, ResourceTracker::default());
        let mut tables = SessionTables::default();
        let program = Program::for_tests();
        program.with_test_vm(&mut heap, &mut tables, |vm| {
            let value = allocate_string_on_heap("a".repeat(128 * 1024), vm.heap);
            defer_drop!(value, vm);
            let text = PyStr::from_value(value, vm).unwrap();
            assert_eq!(text.known_char_len(vm), None);
            let start = Anchor { character: 0, byte: 0 };
            assert_eq!(text.char_index_of(5, start, vm).unwrap(), 5);
            assert_eq!(text.known_char_len(vm), Some(128 * 1024));
            assert_eq!(text.char_index_of(10, start, vm).unwrap(), 10);
        });
    }

    #[test]
    fn len_checks_deadline_before_counting_uncached_unicode() {
        let limits = monty_types::ResourceLimits::default().max_feed_duration(Duration::ZERO);
        let mut heap = TrackedHeap::new(16, ResourceTracker::new(limits));
        let mut tables = SessionTables::default();
        let program = Program::for_tests();
        heap.tracker.on_execution_start();
        program.with_test_vm(&mut heap, &mut tables, |vm| {
            let value = allocate_string_on_heap("é🐍".repeat(32_768), vm.heap);
            defer_drop!(value, vm);
            let args = ArgValues::One(value.clone_with_heap(vm.heap));
            assert!(matches!(
                BuiltinsFunctions::Len.call(vm, args),
                Err(RunError::UncatchableExc(raise)) if raise.exc.exc_type() == ExcType::TimeoutError
            ));
            let text = PyStr::from_value(value, vm).unwrap();
            assert_eq!(text.known_char_len(vm), None);
        });
    }

    #[test]
    fn small_indices_skip_the_uncached_count() {
        let limits = monty_types::ResourceLimits::default().max_feed_duration(Duration::ZERO);
        let mut heap = TrackedHeap::new(16, ResourceTracker::new(limits));
        let mut tables = SessionTables::default();
        let program = Program::for_tests();
        heap.tracker.on_execution_start();
        program.with_test_vm(&mut heap, &mut tables, |vm| {
            let value = allocate_string_on_heap("é🐍".repeat(32_768), vm.heap);
            defer_drop!(value, vm);
            let text = PyStr::from_value(value, vm).unwrap();
            assert_eq!(text.character_at(0, vm).unwrap(), Some('é'));
            assert_eq!(text.character_at(-1, vm).unwrap(), Some('🐍'));
            assert_eq!(text.character_at(1, vm).unwrap(), Some('🐍'));
            assert_eq!(text.character_at(-2, vm).unwrap(), Some('é'));
            assert_eq!(text.character_at(127, vm).unwrap(), Some('🐍'));
            assert_eq!(text.character_at(-128, vm).unwrap(), Some('é'));
            assert_eq!(text.character_at(i64::MAX, vm).unwrap(), None);
            assert_eq!(text.character_at(i64::MIN, vm).unwrap(), None);
            assert!(text.character_at(128, vm).is_err());
            assert_eq!(text.known_char_len(vm), None);
        });
    }

    #[test]
    fn search_offsets_reuse_known_boundaries() {
        let limits = monty_types::ResourceLimits::default().max_feed_duration(Duration::ZERO);
        let mut heap = TrackedHeap::new(16, ResourceTracker::new(limits));
        let mut tables = SessionTables::default();
        let program = Program::for_tests();
        heap.tracker.on_execution_start();
        program.with_test_vm(&mut heap, &mut tables, |vm| {
            let value = allocate_string_on_heap("é".repeat(48_000), vm.heap);
            defer_drop!(value, vm);
            let text = PyStr::from_value(value, vm).unwrap();
            assert!(!text.is_ascii(vm));
            let origin = Anchor { character: 0, byte: 0 };
            assert_eq!(text.char_index_of(60_000, origin, vm).unwrap(), 30_000);
            assert_eq!(text.known_char_len(vm), None);

            let value = Value::allocate(
                HeapStr::with_char_len("é".repeat(80_000).into_boxed_str(), 80_000),
                vm.heap,
            );
            defer_drop!(value, vm);
            let text = PyStr::from_value(value, vm).unwrap();
            let (start, end) = text.byte_range(32_760, 32_800, vm).unwrap();
            assert_eq!((start.character, start.byte, end), (32_760, 65_520, 65_600));

            let start = Anchor {
                character: 40_000,
                byte: 80_000,
            };
            assert_eq!(text.char_index_of(start.byte, start, vm).unwrap(), 40_000);
            assert_eq!(text.char_index_of(start.byte + 4, start, vm).unwrap(), 40_002);
            assert_eq!(text.char_index_of(159_998, origin, vm).unwrap(), 79_999);
        });
    }

    #[test]
    fn joining_heap_strings_reuses_only_known_character_counts() {
        let mut heap = TrackedHeap::new(16, ResourceTracker::default());
        let mut tables = SessionTables::default();
        let program = Program::for_tests();
        program.with_test_vm(&mut heap, &mut tables, |vm| {
            for known in [false, true] {
                let value = allocate_string_on_heap("é".repeat(16), vm.heap);
                defer_drop!(value, vm);
                let separator = allocate_string_on_heap("β".repeat(8), vm.heap);
                defer_drop!(separator, vm);
                let text = PyStr::from_value(value, vm).unwrap();
                let separator = PyStr::from_value(separator, vm).unwrap();
                if known {
                    assert_eq!(text.checked_char_len(vm).unwrap(), 16);
                    assert_eq!(separator.checked_char_len(vm).unwrap(), 8);
                }
                let iterable = List::allocate(
                    vec![value.clone_with_heap(vm.heap), value.clone_with_heap(vm.heap)],
                    vm.heap,
                );
                let result = str_join(&separator, iterable, vm).unwrap();
                defer_drop!(result, vm);
                let joined = PyStr::from_value(result, vm).unwrap();
                assert_eq!(text.known_char_len(vm), known.then_some(16));
                assert_eq!(separator.known_char_len(vm), known.then_some(8));
                assert_eq!(joined.known_char_len(vm), known.then_some(40));
                assert_eq!(joined.checked_char_len(vm).unwrap(), 40);
                assert_eq!(
                    joined.as_str(vm),
                    format!("{}{}{}", "é".repeat(16), "β".repeat(8), "é".repeat(16))
                );
            }
        });
    }

    #[test]
    fn heap_string_metadata_survives_text_only_serialization() {
        assert_eq!(
            size_of::<HeapStr>(),
            size_of::<(Box<str>, Cell<Option<HashValue>>, Cell<Option<bool>>)>()
        );
        for text in ["", "abcdefghijklmnop", "aé🐍e\u{301}", "éééééééééééééééé"] {
            let value = HeapStr::new(text.into());
            assert_eq!(value.checked_char_len(|| Ok::<_, ()>(())), Ok(text.chars().count()));
            let encoded = minicbor_serde::to_vec(&value).unwrap();
            assert_eq!(encoded, minicbor_serde::to_vec(text).unwrap());
            let restored: HeapStr = minicbor_serde::from_slice(&encoded).unwrap();
            for value in [value, restored] {
                assert_eq!(value.checked_char_len(|| Ok::<_, ()>(())), Ok(text.chars().count()));
                assert_eq!(value.is_ascii(), text.is_ascii());
            }
        }
        assert_eq!(HeapStr::default().checked_char_len(|| Ok::<_, ()>(())), Ok(0));
        assert!(HeapStr::default().is_ascii());
    }

    #[test]
    fn characters_use_reserved_or_inline_storage() {
        let heap = TrackedHeap::new(16, ResourceTracker::default());
        for character in ['\0', 'a', '\x7f'] {
            assert!(
                matches!(Value::from_char(character, &heap), Value::InternString(id) if id == StringId::from_ascii(character as u8))
            );
        }
        for character in ['é', '中', '🐍'] {
            let Value::InlineString(value) = Value::from_char(character, &heap) else {
                unreachable!("non-ASCII characters fit inline")
            };
            assert_eq!(value.as_str(), character.to_string());
        }
    }

    #[test]
    fn comparisons_agree_across_string_storage_kinds() {
        let texts = [
            "",
            "\0",
            "\0\0",
            "a",
            "a\0",
            "a\0\0",
            "1234",
            "1235",
            "é",
            "é\0",
            "🐍",
            "éééééééa",
            "abcdefghijklmno",
            "abcdefghijklmn",
            "\u{e000}",
            "\u{10000}",
        ];
        let mut heap = TrackedHeap::new(16, ResourceTracker::default());
        let mut tables = SessionTables::default();
        let program = Program::for_tests();
        let ids: Vec<_> = {
            let mut interns = crate::intern::CompileInterns::direct(&mut tables.interns);
            texts.iter().map(|text| interns.intern(text)).collect()
        };

        program.with_test_vm(&mut heap, &mut tables, |vm| {
            let values: Vec<_> = texts
                .iter()
                .zip(ids)
                .flat_map(|(text, id)| {
                    [
                        Value::InternString(id),
                        Value::InlineString(InlineStr::new(text).unwrap()),
                        allocate_string_on_heap(*text, vm.heap),
                    ]
                })
                .collect();
            defer_drop!(values, vm);

            for lhs in values {
                for rhs in values {
                    let expected = lhs.as_str(vm) == rhs.as_str(vm);
                    assert_eq!(lhs.py_eq_impl(rhs, vm).unwrap(), Some(expected));
                    assert_eq!(lhs.py_eq_operator(rhs, vm).unwrap(), expected);
                    let view = PyStr::from_value(lhs, vm).unwrap();
                    assert_eq!(view.py_eq_impl(rhs, vm).unwrap(), Some(expected));
                    let order = lhs.as_str(vm).unwrap().cmp(rhs.as_str(vm).unwrap());
                    let other_view = PyStr::from_value(rhs, vm).unwrap();
                    assert_eq!(view.py_cmp(&other_view, vm).unwrap(), CmpOrder::Ordered(order));
                    assert_eq!(lhs.py_cmp(rhs, vm).unwrap(), CmpOrder::Ordered(order));
                }
                assert_eq!(lhs.py_eq_impl(&Value::Int(7), vm).unwrap(), None);
                let view = PyStr::from_value(lhs, vm).unwrap();
                assert_eq!(view.py_eq_impl(&Value::Int(7), vm).unwrap(), None);
            }
        });
    }

    #[test]
    fn string_views_preserve_identity_and_content_across_storage_kinds() {
        let mut heap = TrackedHeap::new(16, ResourceTracker::default());
        let mut tables = SessionTables::default();
        let program = Program::for_tests();

        program.with_test_vm(&mut heap, &mut tables, |vm| {
            let values = vec![
                Value::InternString(StringId::from_ascii(b'a')),
                Value::from_str("abcdefghijklmno", vm.heap),
                allocate_string_on_heap("abcdefghijklmno", vm.heap),
            ];
            defer_drop!(values, vm);

            for value in values {
                let view = PyStr::from_value(value, vm).unwrap();
                assert_eq!(view.py_type(vm), Type::Str);
                assert!(view.py_identity() == Identity::new(value));
                assert_eq!(view.py_eq_impl(&Value::Int(7), vm).unwrap(), None);

                let text = view.as_str(vm).to_owned();
                let equal = allocate_string_on_heap(text.clone(), vm.heap);
                defer_drop!(equal, vm);
                assert_eq!(view.py_eq_impl(equal, vm).unwrap(), Some(true));

                let copied = view.py_str(vm).unwrap();
                defer_drop!(copied, vm);
                assert_eq!(copied.as_str(vm), Some(text.as_str()));
                assert!(Identity::new(copied) == Identity::new(value));
            }
        });
    }
}

/// Clamps `pos..endpos` into `0..len` as `re`'s `pos` and `endpos` are, or `None` when `pos` is past `endpos`.
///
/// Negative offsets clamp to 0, and offsets beyond `usize` (`i64::MAX` on 32-bit targets) to `len`.
pub(crate) fn clamped_range(pos: i64, endpos: i64, len: usize) -> Option<Range<usize>> {
    let clamp = |offset: i64| usize::try_from(offset.max(0)).map_or(len, |offset| offset.min(len));
    let (start, end) = (clamp(pos), clamp(endpos));
    (start <= end).then_some(start..end)
}

#[cfg(test)]
#[path = "../../../tests/unit/format_template.rs"]
mod format_template_tests;
