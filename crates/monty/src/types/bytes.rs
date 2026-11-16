use std::{array, cell::Cell, ffi::c_int, fmt::Write, ops, str};

use memchr::memmem::{Finder, FinderRev};
use monty_macros::pyattrs;
use monty_types::{ResourceError, ResourceTracker};
pub use monty_types::{bytes_repr, bytes_repr_fmt};
use num_traits::ToPrimitive;
use smallvec::smallvec;

use super::{CmpOrder, LazyHeapSet, PyTrait, Type, TypeRef};
/// Python bytes type, wrapping a `Vec<u8>`.
///
/// This type provides Python bytes semantics with operations on ASCII bytes only.
/// Unlike str methods which operate on Unicode codepoints, bytes methods only
/// recognize ASCII characters (0-127) for case transformations and predicates.
///
/// # Implemented Methods
///
/// ## Encoding/Decoding
/// - `decode([encoding[, errors]])` - Decode to string (UTF-8, ASCII, UTF-16/32)
/// - `hex([sep[, bytes_per_sep]])` - Return hex string representation
/// - `fromhex(string)` - Create bytes from hex string (classmethod)
///
/// ## Simple Transformations
/// - `lower()` - Convert ASCII uppercase to lowercase
/// - `upper()` - Convert ASCII lowercase to uppercase
/// - `capitalize()` - First byte uppercase, rest lowercase
/// - `title()` - Titlecase ASCII letters
/// - `swapcase()` - Swap ASCII case
///
/// ## Predicates
/// - `isalpha()` - All bytes are ASCII letters
/// - `isdigit()` - All bytes are ASCII digits
/// - `isalnum()` - All bytes are ASCII alphanumeric
/// - `isspace()` - All bytes are ASCII whitespace
/// - `islower()` - Has cased bytes, all lowercase
/// - `isupper()` - Has cased bytes, all uppercase
/// - `isascii()` - All bytes are ASCII (0-127)
/// - `istitle()` - Titlecased
///
/// ## Search Methods
/// - `count(sub[, start[, end]])` - Count non-overlapping occurrences
/// - `find(sub[, start[, end]])` - Find first occurrence (-1 if not found)
/// - `rfind(sub[, start[, end]])` - Find last occurrence (-1 if not found)
/// - `index(sub[, start[, end]])` - Find first occurrence (raises ValueError)
/// - `rindex(sub[, start[, end]])` - Find last occurrence (raises ValueError)
/// - `startswith(prefix[, start[, end]])` - Check if starts with prefix
/// - `endswith(suffix[, start[, end]])` - Check if ends with suffix
///
/// ## Strip/Trim Methods
/// - `strip([chars])` - Remove leading/trailing bytes
/// - `lstrip([chars])` - Remove leading bytes
/// - `rstrip([chars])` - Remove trailing bytes
/// - `removeprefix(prefix)` - Remove prefix if present
/// - `removesuffix(suffix)` - Remove suffix if present
///
/// ## Split Methods
/// - `split([sep[, maxsplit]])` - Split on separator
/// - `rsplit([sep[, maxsplit]])` - Split from right
/// - `splitlines([keepends])` - Split on line boundaries
/// - `partition(sep)` - Split into 3 parts at first sep
/// - `rpartition(sep)` - Split into 3 parts at last sep
///
/// ## Replace/Padding Methods
/// - `replace(old, new[, count])` - Replace occurrences
/// - `center(width[, fillbyte])` - Center with fill byte
/// - `ljust(width[, fillbyte])` - Left justify with fill byte
/// - `rjust(width[, fillbyte])` - Right justify with fill byte
/// - `zfill(width)` - Pad with zeros
///
/// ## Other Methods
/// - `expandtabs([tabsize])` - Expand tabs to spaces (default tabsize=8)
/// - `join(iterable)` - Join bytes sequences
/// - `maketrans(frm, to)` - Create translation table (staticmethod)
/// - `translate(table[, delete])` - Character translation
use crate::types::Slice;
use crate::{
    args::{ArgValues, FromArgs, StrArg},
    bytecode::{CallResult, VM},
    codecs::Codec,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult, SimpleException},
    hash::{HashValue, hash_python_bytes},
    heap::{DropGuard, Heap, HeapData, HeapId, HeapItem, HeapObjectRead, HeapReader, HeapView, heap_read_ref_as_field},
    identity::Identity,
    intern::{BytesId, StaticStrings},
    percent_format::{copy_bytes_template, percent_format_bytes},
    py_attrs::PyAttrs,
    py_value::PyValue,
    resource_checks::{
        check_estimated_size, check_repeat_size, check_replace_size, push_checked, repeated_len, try_vec_with_capacity,
    },
    types::{
        List,
        iter::{checked_preallocation_hint, collect_owned_iterable},
        py_trait::PyObjectIdentity,
        slice::{SearchRange, search_range_with_len},
    },
    value::{VALUE_SIZE, Value, eq_bytes},
};

// =============================================================================
// ASCII byte helper functions
// ======================================================================
/// Returns true if the byte is Python ASCII whitespace.
///
/// Python considers these bytes as whitespace: space, tab, newline, carriage return,
/// vertical tab (0x0b), and form feed (0x0c). Note: Rust's `is_ascii_whitespace()`
/// does not include vertical tab (0x0b).
#[inline]
fn is_py_whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// Gets the byte at a given index, handling negative indices.
///
/// Returns `None` if the index is out of bounds.
/// Negative indices count from the end: -1 is the last byte.
pub fn get_byte_at_index(bytes: &[u8], index: i64) -> Option<u8> {
    let len = i64::try_from(bytes.len()).ok()?;
    let normalized = if index < 0 { index + len } else { index };

    if normalized < 0 || normalized >= len {
        return None;
    }

    let idx = usize::try_from(normalized).ok()?;
    Some(bytes[idx])
}

/// Python bytes value stored on the heap.
///
/// Wraps a `Vec<u8>` and provides Python-compatible operations.
/// See the module-level documentation for implemented and unimplemented methods.
///
/// Carries an inline `cached_hash` field (skipped on serde) so a `Bytes` only
/// computes its Python hash once. See [`super::HeapStr`] for the same pattern.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub(crate) struct Bytes(
    #[serde(with = "serde_bytes")] Vec<u8>,
    #[serde(skip)] Cell<Option<HashValue>>,
);

impl PartialEq for Bytes {
    /// Compares only the byte content — `cached_hash` is a pure optimisation.
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Bytes {
    /// Creates a new Bytes from a byte vector.
    #[must_use]
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes, Cell::new(None))
    }

    /// Returns a reference to the inner byte slice.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    /// Creates bytes from the `bytes()` constructor call.
    ///
    /// - `bytes()` with no args returns empty bytes
    /// - `bytes(int)` returns bytes of that length filled with zeros
    /// - `bytes(string, encoding, errors)` encodes via the codec registry —
    ///   like CPython, a str source *requires* an encoding
    /// - `bytes(bytes)` returns the existing bytes object
    /// - `bytes(iterable)` builds bytes from an iterable of integers in `0..256`
    pub fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
        let BytesInitArgs {
            source,
            encoding,
            errors,
        } = BytesInitArgs::from_args(args, vm)?;
        defer_drop!(source, vm);
        defer_drop!(encoding, vm);
        defer_drop!(errors, vm);

        let new_data = match (source.as_ref().map(|v| v.py_value(vm)), encoding, errors) {
            (None, None, None) => Vec::new(),
            (Some(PyValue::Str(s)), Some(encoding), errors) => {
                let errors = errors.as_ref().map_or("strict", |e| e.as_str(vm));
                let encoding = encoding.as_str(vm);
                let codec = Codec::find(encoding).ok_or_else(|| ExcType::lookup_error_unknown_encoding(encoding))?;
                codec.encode(s.as_str(vm), errors, &vm.heap.tracker)?
            }
            (Some(PyValue::Bytes(_)), None, None) => return Ok(source.as_ref().unwrap().clone_with_heap(vm.heap)),
            (Some(PyValue::Str(_)), None, _) => return Err(ExcType::type_error_string_without_encoding()),
            (_, Some(_), _) => return Err(ExcType::type_error_encoding_without_string()),
            (_, None, Some(_)) => return Err(ExcType::type_error_errors_without_string()),
            (Some(py_val), None, None) => {
                drop(py_val);
                let source_val = source.as_ref().unwrap();
                if let Some(data) = try_bytes_from_size(source_val, vm)? {
                    data
                } else {
                    if let Some(data) = source_val.get_as::<super::ByteArray>(vm.heap) {
                        vm.heap.tracker.check_allocation(data.as_slice().len())?;
                        return Ok(allocate_bytes(data.as_slice().to_vec(), vm.heap));
                    }
                    let iterator = match source_val.py_iter(vm).and_then(|call| call.require_synchronous(vm)) {
                        Ok(iter) => iter,
                        Err(e) if e.is_catchable(ExcType::TypeError) => {
                            return Err(ExcType::type_error_bytes_init(&source_val.py_type_name(vm)));
                        }
                        Err(e) => return Err(e),
                    };
                    collect_bytes_from_iterator(iterator, vm)?
                }
            }
        };
        Ok(Value::allocate(Self::new(new_data), vm.heap))
    }
}

/// Allocates a zero-filled byte buffer for `bytes(count)`.
fn bytes_from_count(count: i64, vm: &VM<'_>) -> RunResult<Vec<u8>> {
    if count < 0 {
        return Err(ExcType::value_error_negative_bytes_count());
    }
    // Fallible on a 32-bit target (`wasm32-wasip1`), where `bytes(2**40)`
    // is a count no `usize` can hold. On 64-bit the conversion always
    // succeeds and the size check below rejects it with `MemoryError`.
    let size = usize::try_from(count).map_err(|_| ExcType::overflow_index_sized_int())?;
    // Pre-check the requested size against resource limits before
    // touching the global allocator. Without this, `bytes(n)` for a
    // very large `n` would attempt the native allocation directly
    // and abort the host on failure rather than raising MemoryError.
    // Mirrors the guard already used by `bytes.ljust`/`zfill`/`*`.
    check_repeat_size(size, 1, &vm.heap.tracker)?;
    Ok(vec![0u8; size])
}

/// Attempts to interpret `source` as an integer count for `bytes(count)` via `__index__`.
fn try_bytes_from_size(source: &Value, vm: &mut VM<'_>) -> RunResult<Option<Vec<u8>>> {
    let count = match source {
        Value::Int(n) => *n,
        Value::Bool(b) => i64::from(*b),
        _ => {
            let index = match source.py_index_impl(vm) {
                Ok(Some(index)) => index,
                Ok(None) => return Ok(None),
                Err(e) if e.is_catchable(ExcType::TypeError) => return Ok(None),
                Err(e) => return Err(e),
            };
            defer_drop!(index, vm);
            match index {
                Value::Int(n) => *n,
                Value::Bool(b) => i64::from(*b),
                _ => index
                    .as_long_int(vm)
                    .and_then(ToPrimitive::to_i64)
                    .ok_or_else(ExcType::overflow_index_sized_int)?,
            }
        }
    };
    bytes_from_count(count, vm).map(Some)
}

/// Drains an owned Python iterator of byte values (integers in 0..=255) into a `Vec<u8>`.
pub(crate) fn collect_bytes_from_iterator(iterator: Value, vm: &mut VM<'_>) -> RunResult<Vec<u8>> {
    defer_drop!(iterator, vm);
    let mut iterator = iterator.read(vm);
    let preallocation_hint = checked_preallocation_hint(iterator.iter_size_hint(vm), 1, &vm.heap.tracker)?;
    let mut bytes = Vec::with_capacity(preallocation_hint);

    while let Some(item) = iterator.py_next(vm)? {
        let byte = {
            defer_drop!(item, vm);
            let index_val = item.py_index(vm)?;
            defer_drop!(index_val, vm);
            match index_val {
                Value::Int(n) => u8::try_from(*n).map_err(|_| ExcType::value_error_bytes_range())?,
                Value::Bool(b) => u8::from(*b),
                _ => index_val
                    .as_long_int(vm)
                    .and_then(ToPrimitive::to_u8)
                    .ok_or_else(ExcType::value_error_bytes_range)?,
            }
        };
        vm.heap.tracker.check_growth(bytes.len(), bytes.capacity(), 1)?;
        bytes.push(byte);
        check_estimated_size(bytes.len(), &vm.heap.tracker)
            .and_then(|()| vm.heap.tracker.check_time_every(bytes.len()))?;
    }

    Ok(bytes)
}

/// Argument shape for `bytes(source=..., encoding=..., errors=...)`, all
/// pos-or-keyword. Unlike `str()`, CPython's `bytes_new` reports wrong-typed
/// `encoding`/`errors` with `_PyArg_BadArgument`'s wording (`must be str, not
/// None` for `None`), which is exactly the macro's `bad_arg_named` form.
#[derive(FromArgs)]
#[from_args(name = "bytes", at_most_total, bad_arg_named)]
struct BytesInitArgs {
    #[from_args(default)]
    source: Option<Value>,
    #[from_args(default)]
    encoding: Option<StrArg>,
    #[from_args(default)]
    errors: Option<StrArg>,
}

/// Concatenates two byte strings into a tracked heap value.
pub(crate) fn concat_bytes(lhs: &[u8], rhs: &[u8], heap: &Heap) -> Result<Value, ResourceError> {
    let result_len = lhs.len().saturating_add(rhs.len());
    check_repeat_size(result_len, 1, &heap.tracker)?;
    let mut result = Vec::with_capacity(result_len);
    result.extend_from_slice(lhs);
    result.extend_from_slice(rhs);
    Ok(Value::allocate(Bytes::from(result), heap))
}

/// Repeats bytes after validating the allocation against resource limits.
///
/// Raises CPython's `OverflowError` past `isize::MAX` bytes and `MemoryError` when the
/// allocator refuses, where `slice::repeat` would panic or abort with no memory limit set.
fn repeat_bytes(value: &[u8], count: usize, vm: &VM<'_>) -> RunResult<Option<Value>> {
    let total = repeated_len(value.len(), count, 1).map_err(|_| ExcType::repeated_bytes_too_long())?;
    check_repeat_size(value.len(), count, &vm.heap.tracker)?;
    let mut repeated = try_vec_with_capacity(total)?;
    if total > 0 {
        repeated.extend_from_slice(value);
        while repeated.len() < total {
            repeated.extend_from_within(..repeated.len().min(total - repeated.len()));
        }
    }
    Ok(Some(Value::allocate(Bytes::from(repeated), vm.heap)))
}

/// An allocation-free bytes view retaining its interned or heap identity.
/// Heap handles can remain live across `__index__` calls without borrowing the buffer.
pub(crate) enum PyBytes<'h> {
    Interned(BytesId),
    Heap(HeapObjectRead<'h, Bytes>),
}

impl<'h> PyBytes<'h> {
    /// Borrows the buffer only for the duration of the heap borrow.
    pub(crate) fn as_slice<'a>(&'a self, vm: &'a VM<'h>) -> &'a [u8] {
        match self {
            Self::Interned(id) => vm.interns.get_bytes(*id),
            Self::Heap(value) => value.get(vm.heap).as_slice(),
        }
    }
}

impl PyObjectIdentity for PyBytes<'_> {
    fn py_identity(&self) -> Identity {
        match self {
            Self::Interned(id) => Identity::InternBytes(id.index()),
            Self::Heap(value) => value.py_identity(),
        }
    }
}

impl<'h> PyTrait<'h> for PyBytes<'h> {
    fn py_is_iterable(&self, _vm: &VM<'h>) -> bool {
        true
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        match self {
            Self::Interned(id) => Ok(CallResult::Value(BytesIterator::from_intern(*id, vm))),
            Self::Heap(value) => value.py_iter(vm),
        }
    }

    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        match self {
            Self::Interned(id) => Ok(Some(vm.interns.bytes_hash(*id))),
            Self::Heap(value) => value.py_hash(vm),
        }
    }

    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::Bytes.into()
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        match self {
            Self::Interned(id) => Value::InternBytes(*id).py_eq_impl(other, vm),
            Self::Heap(value) => value.py_eq_impl(other, vm),
        }
    }

    fn py_len(&self, vm: &VM<'h>) -> Option<usize> {
        Some(self.as_slice(vm).len())
    }

    fn py_bool(&self, vm: &mut VM<'h>) -> RunResult<bool> {
        Ok(!self.as_slice(vm).is_empty())
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        Ok(bytes_repr_fmt(self.as_slice(vm), f)?)
    }

    fn py_contains_impl(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        bytes_contains(self.as_slice(vm), item, vm).map(Some)
    }

    fn py_mul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(count) = other.py_value(vm).repeat_count(vm)? else {
            return Ok(None);
        };
        repeat_bytes(self.as_slice(vm), count, vm)
    }

    fn py_rmul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.py_mul_impl(other, vm)
    }

    fn py_add_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        bytes_add(self.as_slice(vm), other, vm)
    }

    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        match self {
            Self::Interned(id) => bytes_getitem(&*vm.heap.protect(vm.interns.get_bytes(*id)), key, vm),
            Self::Heap(value) => value.py_getitem(key, vm),
        }
    }

    fn py_mod_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let template = copy_bytes_template(self.as_slice(vm), &vm.heap.tracker)?;
        percent_format_bytes(&template, other, vm).map(Some)
    }
}

impl From<Vec<u8>> for Bytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self::new(bytes)
    }
}

impl From<&[u8]> for Bytes {
    fn from(bytes: &[u8]) -> Self {
        Self::new(bytes.to_vec())
    }
}

impl From<Bytes> for Vec<u8> {
    fn from(bytes: Bytes) -> Self {
        bytes.0
    }
}

impl ops::Deref for Bytes {
    type Target = Vec<u8>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, Bytes> {
    /// One-sided implementation of Python membership (`__contains__`).
    fn py_contains_impl(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        bytes_contains(self.get(vm.heap).as_slice(), item, vm).map(Some)
    }

    fn py_is_iterable(&self, _vm: &VM<'h>) -> bool {
        true
    }

    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::Bytes.into()
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        Ok(CallResult::Value(BytesIterator::from_heap(self.id(), vm)))
    }

    fn py_len(&self, vm: &VM<'h>) -> Option<usize> {
        Some(self.get(vm.heap).0.len())
    }

    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = heap_read_ref_as_field!(self, Bytes, 0);
        bytes_getitem(&bytes.as_slice(), key, vm)
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        // Heap bytes equal interned or heap bytes with the same content.
        Ok(eq_bytes(self.get(vm.heap).as_slice(), other, vm))
    }

    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        let b = self.get(vm.heap);
        if let Some(cached) = b.1.get() {
            return Ok(Some(cached));
        }
        // Delegates to the canonical helper used by both heap and intern paths;
        // an interned `b"foo"` and a heap `b"foo"` must hash identically for
        // dict lookup to work.
        let hash = hash_python_bytes(b.as_slice());
        b.1.set(Some(hash));
        Ok(Some(hash))
    }

    fn py_cmp(&self, other: &Self, vm: &mut VM<'h>) -> RunResult<CmpOrder> {
        Ok(CmpOrder::Ordered(self.get(vm.heap).0.cmp(&other.get(vm.heap).0)))
    }

    fn py_bool(&self, vm: &mut VM<'h>) -> RunResult<bool> {
        Ok(!self.get(vm.heap).0.is_empty())
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        Ok(bytes_repr_fmt(&self.get(vm.heap).0, f)?)
    }

    fn py_add_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        bytes_add(self.get(vm.heap).as_slice(), other, vm)
    }

    /// `bytes % args` is printf-style formatting, see `percent_format`.
    fn py_mod_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let template = copy_bytes_template(self.get(vm.heap).as_slice(), &vm.heap.tracker)?;
        percent_format_bytes(&template, other, vm).map(Some)
    }
}

/// Concatenation shared by logical bytes views and concrete heap dispatch.
fn bytes_add(bytes: &[u8], other: &Value, vm: &VM<'_>) -> RunResult<Option<Value>> {
    match other.as_buffer(vm) {
        Some(other) => Ok(Some(concat_bytes(bytes, other, vm.heap)?)),
        None => Ok(None),
    }
}

/// Indexes a protected buffer, allowing `__index__` to run before borrowing it.
pub(crate) fn bytes_getitem<'h>(bytes: &impl HeapView<'h, [u8]>, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
    if let Some(slice) = key.get_as::<Slice>(vm.heap) {
        let bytes = bytes.get(vm.heap);
        let (start, stop, step) = slice.indices(bytes.len())?;
        let distance = if step > 0 { stop - start } else { start - stop };
        let count = if distance > 0 {
            usize::try_from((distance.unsigned_abs() - 1) / step.unsigned_abs() + 1).expect("slice length fits usize")
        } else {
            0
        };
        vm.heap.tracker.check_allocation(count)?;
        let mut result = Vec::with_capacity(count);
        let mut index = start;
        for i in 0..count {
            vm.heap.tracker.check_time_every(i)?;
            result.push(bytes[usize::try_from(index).expect("normalized slice index")]);
            index = index.saturating_add(step);
        }
        Ok(allocate_bytes(result, vm.heap))
    } else {
        let index = key.as_index(vm, Type::Bytes)?;
        let byte = get_byte_at_index(bytes.get(vm.heap), index).ok_or_else(ExcType::bytes_index_error)?;
        Ok(Value::Int(i64::from(byte)))
    }
}

impl HeapItem for Bytes {
    fn py_dec_ref_ids(&mut self, _stack: &mut Vec<HeapId>) {
        // No-op: bytes don't hold Value references
    }
}

/// Calls a bytes method on a byte slice.
///
/// This is the unified implementation for bytes method calls, used by both
/// heap-allocated `Bytes` (via `py_call_attr`) and interned bytes literals
/// (`Value::InternBytes`).
pub(crate) fn call_bytes_method_impl<'h>(
    bytes: &impl HeapView<'h, [u8]>,
    method: StaticStrings,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<Value> {
    match method {
        // Decode method
        StaticStrings::Decode => bytes_decode(bytes, args, vm),
        // Simple transformations (no arguments)
        StaticStrings::Lower => {
            args.check_zero_args("bytes.lower", vm.heap)?;
            bytes_lower(bytes, vm)
        }
        StaticStrings::Upper => {
            args.check_zero_args("bytes.upper", vm.heap)?;
            bytes_upper(bytes, vm)
        }
        StaticStrings::Capitalize => {
            args.check_zero_args("bytes.capitalize", vm.heap)?;
            bytes_capitalize(bytes, vm)
        }
        StaticStrings::Title => {
            args.check_zero_args("bytes.title", vm.heap)?;
            bytes_title(bytes, vm)
        }
        StaticStrings::Swapcase => {
            args.check_zero_args("bytes.swapcase", vm.heap)?;
            bytes_swapcase(bytes, vm)
        }
        // Predicate methods (no arguments, return bool)
        StaticStrings::Isalpha => {
            args.check_zero_args("bytes.isalpha", vm.heap)?;
            Ok(Value::Bool(bytes_isalpha(bytes.get(vm.heap))))
        }
        StaticStrings::Isdigit => {
            args.check_zero_args("bytes.isdigit", vm.heap)?;
            Ok(Value::Bool(bytes_isdigit(bytes.get(vm.heap))))
        }
        StaticStrings::Isalnum => {
            args.check_zero_args("bytes.isalnum", vm.heap)?;
            Ok(Value::Bool(bytes_isalnum(bytes.get(vm.heap))))
        }
        StaticStrings::Isspace => {
            args.check_zero_args("bytes.isspace", vm.heap)?;
            Ok(Value::Bool(bytes_isspace(bytes.get(vm.heap))))
        }
        StaticStrings::Islower => {
            args.check_zero_args("bytes.islower", vm.heap)?;
            Ok(Value::Bool(bytes_islower(bytes.get(vm.heap))))
        }
        StaticStrings::Isupper => {
            args.check_zero_args("bytes.isupper", vm.heap)?;
            Ok(Value::Bool(bytes_isupper(bytes.get(vm.heap))))
        }
        StaticStrings::Isascii => {
            args.check_zero_args("bytes.isascii", vm.heap)?;
            Ok(Value::Bool(bytes.get(vm.heap).iter().all(|&b| b <= 127)))
        }
        StaticStrings::Istitle => {
            args.check_zero_args("bytes.istitle", vm.heap)?;
            Ok(Value::Bool(bytes_istitle(bytes.get(vm.heap))))
        }
        // Search methods
        StaticStrings::Count => bytes_count(bytes, args, vm),
        StaticStrings::Find => bytes_find(bytes, args, vm),
        StaticStrings::Rfind => bytes_rfind(bytes, args, vm),
        StaticStrings::Index => bytes_index(bytes, args, vm),
        StaticStrings::Rindex => bytes_rindex(bytes, args, vm),
        StaticStrings::Startswith => bytes_startswith(bytes, args, vm),
        StaticStrings::Endswith => bytes_endswith(bytes, args, vm),
        // Strip/trim methods
        StaticStrings::Strip => bytes_strip(bytes, args, vm),
        StaticStrings::Lstrip => bytes_lstrip(bytes, args, vm),
        StaticStrings::Rstrip => bytes_rstrip(bytes, args, vm),
        StaticStrings::Removeprefix => bytes_removeprefix(bytes, args, vm),
        StaticStrings::Removesuffix => bytes_removesuffix(bytes, args, vm),
        // Split methods
        StaticStrings::Split => bytes_split(bytes, args, vm),
        StaticStrings::Rsplit => bytes_rsplit(bytes, args, vm),
        StaticStrings::Splitlines => bytes_splitlines(bytes, args, vm),
        StaticStrings::Partition => bytes_partition(bytes, args, vm),
        StaticStrings::Rpartition => bytes_rpartition(bytes, args, vm),
        // Replace/padding methods
        StaticStrings::Replace => bytes_replace(bytes, args, vm),
        StaticStrings::Center => bytes_center(bytes, args, vm),
        StaticStrings::Ljust => bytes_ljust(bytes, args, vm),
        StaticStrings::Rjust => bytes_rjust(bytes, args, vm),
        StaticStrings::Zfill => bytes_zfill(bytes, args, vm),
        // Join method
        StaticStrings::Join => {
            let iterable = args.get_one_arg("bytes.join", vm.heap)?;
            bytes_join(bytes, iterable, vm)
        }
        // Hex method
        StaticStrings::Hex => bytes_hex(bytes, args, vm),
        // fromhex is a classmethod but also accessible on instances
        StaticStrings::Fromhex => bytes_fromhex(args, vm),
        _ => {
            args.drop_with(vm.heap);
            Err(ExcType::attribute_error(Type::Bytes, method.into()))
        }
    }
}

/// Implements Python's `bytes.decode([encoding[, errors]])` method.
///
/// Converts bytes to a string. Encoding-name resolution and the codec
/// implementations (UTF-8, ASCII, UTF-16/32 families) live in
/// [`crate::codecs`]. Like CPython, the error handler name is only looked up
/// (and validated) when a byte actually needs handling — see
/// `limitations/encoding.md` for the handful of decode divergences (the
/// surrogate-producing handlers raise `NotImplementedError`).
fn bytes_decode<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let BytesDecodeArgs { encoding, errors } = BytesDecodeArgs::from_args(args, vm)?;
    defer_drop!(errors, vm);
    defer_drop!(encoding, vm);
    let encoding = encoding.as_ref().map_or("utf-8", |e| e.as_str(vm));
    let errors = errors.as_ref().map_or("strict", |e| e.as_str(vm));

    let codec = Codec::find(encoding).ok_or_else(|| ExcType::lookup_error_unknown_encoding(encoding))?;
    let s = codec.decode(bytes.get(vm.heap), errors)?;
    Ok(Value::from_str(s, vm.heap))
}

/// Argument shape for `bytes.decode(encoding='utf-8', errors='strict')`.
///
/// `bad_arg_named` opts in to CPython's `_PyArg_BadArgument` named wording
/// (`decode() argument 'encoding' must be str, not <type>`) so wrong-type
/// errors match the C implementation. Both fields default to absent;
/// CPython rejects explicit `None` here with the bad-arg error, which falls
/// out naturally because `Option<StrArg>::from_value` delegates to
/// `StrArg::from_value` and rejects `Value::None`.
#[derive(FromArgs)]
#[from_args(name = "decode", at_most_total, bad_arg_named)]
struct BytesDecodeArgs {
    #[from_args(default)]
    encoding: Option<StrArg>,
    #[from_args(default)]
    errors: Option<StrArg>,
}

// =============================================================================
// Substring scanning
// ======================================================================//
// Every `bytes` substring operation funnels through the scanners below. A scan
// runs inside one bytecode instruction, so the VM's per-instruction
// `check_time()` cannot preempt it — hence the chunked polling.

/// Bytes scanned between `check_time()` polls.
const SCAN_CHUNK: usize = 64 * 1024;

/// Finds the first occurrence of `needle` in `haystack`.
///
/// Callers must handle the empty needle: it would spin [`count_non_overlapping`].
/// Repeated scans for the same needle should build one [`Finder`] via
/// [`finder_for`] and call [`find_with`] instead — see their docstrings.
fn find_subsequence(haystack: &[u8], needle: &[u8], heap: &Heap) -> Result<Option<usize>, ResourceError> {
    match finder_for(needle, haystack) {
        Some(finder) => find_with(&finder, haystack, heap),
        None => Ok(None),
    }
}

/// Builds a forward finder, or `None` when `needle` cannot fit in `haystack`.
///
/// [`Finder::new`] runs Two-Way preprocessing over the whole needle *before*
/// [`find_with`] reaches its first `check_time()`, so a host-supplied needle
/// longer than the haystack would burn unpolled time on a search that provably
/// cannot match. Every finder must be built through this or [`rfinder_for`].
fn finder_for<'n>(needle: &'n [u8], haystack: &[u8]) -> Option<Finder<'n>> {
    (needle.len() <= haystack.len()).then(|| Finder::new(needle))
}

/// Builds a reverse finder, or `None` when `needle` cannot fit in `haystack`.
///
/// The mirror of [`finder_for`], with the same preprocessing rationale.
fn rfinder_for<'n>(needle: &'n [u8], haystack: &[u8]) -> Option<FinderRev<'n>> {
    (needle.len() <= haystack.len()).then(|| FinderRev::new(needle))
}

/// Finds the first occurrence of `finder`'s needle in `haystack`.
///
/// Chunks overlap by `needle.len() - 1` so boundary-straddling matches are
/// found; the stride never drops below the needle length so that overlap cannot
/// dominate. Above that floor a chunk spans up to `2 * needle.len()`, so a long
/// needle widens the time-limit overshoot — unavoidable, since a window
/// shorter than the needle cannot hold a match. See
/// `limitations/resource_limits.md`.
///
/// Takes the [`Finder`] by reference because constructing one runs Two-Way
/// preprocessing over the needle; callers scanning in a loop (counting,
/// splitting, replacing) build it once rather than per match.
fn find_with(finder: &Finder<'_>, haystack: &[u8], heap: &Heap) -> Result<Option<usize>, ResourceError> {
    let needle_len = finder.needle().len();
    debug_assert!(needle_len > 0, "callers must handle the empty needle");
    let stride = SCAN_CHUNK.max(needle_len);
    let mut start = 0;
    while start < haystack.len() {
        heap.tracker.check_time()?;
        let end = start
            .saturating_add(stride + needle_len.saturating_sub(1))
            .min(haystack.len());
        if let Some(pos) = finder.find(&haystack[start..end]) {
            return Ok(Some(start + pos));
        }
        start += stride;
    }
    Ok(None)
}

/// Finds the last occurrence of `needle` in `haystack`.
///
/// The mirror of [`find_subsequence`]; [`rfind_with`] is the reusable form.
fn rfind_subsequence(haystack: &[u8], needle: &[u8], heap: &Heap) -> Result<Option<usize>, ResourceError> {
    match rfinder_for(needle, haystack) {
        Some(finder) => rfind_with(&finder, haystack, heap),
        None => Ok(None),
    }
}

/// Finds the last occurrence of `finder`'s needle in `haystack`.
///
/// The mirror of [`find_with`], walking chunks from the end; the same
/// preprocessing-reuse rationale applies.
fn rfind_with(finder: &FinderRev<'_>, haystack: &[u8], heap: &Heap) -> Result<Option<usize>, ResourceError> {
    let needle_len = finder.needle().len();
    debug_assert!(needle_len > 0, "callers must handle the empty needle");
    let stride = SCAN_CHUNK.max(needle_len);
    let mut end = haystack.len();
    while end > 0 {
        heap.tracker.check_time()?;
        let start = end.saturating_sub(stride + needle_len.saturating_sub(1));
        if let Some(pos) = finder.rfind(&haystack[start..end]) {
            return Ok(Some(start + pos));
        }
        end = end.saturating_sub(stride);
    }
    Ok(None)
}

/// Counts non-overlapping occurrences of `needle` in `haystack`.
fn count_non_overlapping(haystack: &[u8], needle: &[u8], heap: &Heap) -> Result<usize, ResourceError> {
    let Some(finder) = finder_for(needle, haystack) else {
        return Ok(0);
    };
    let mut count = 0;
    let mut pos = 0;
    while let Some(found) = find_with(&finder, &haystack[pos..], heap)? {
        count += 1;
        pos += found + needle.len();
    }
    Ok(count)
}

/// Implements Python's `bytes.count(sub[, start[, end]])` method.
///
/// Returns the number of non-overlapping occurrences of the subsequence.
fn bytes_count<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let (sub, range) = parse_bytes_sub_args("bytes.count", bytes, args, vm)?;
    let Some((start, end)) = range else {
        // `start` past `end` counts nothing: `b'abc'.count(b'', 2, 1) == 0`
        return Ok(Value::Int(0));
    };

    let slice = &bytes.get(vm.heap)[start..end];
    let count = if sub.is_empty() {
        // Empty subsequence: count positions between each byte plus 1
        slice.len() + 1
    } else {
        count_non_overlapping(slice, &sub, vm.heap)?
    };

    let count_i64 = i64::try_from(count).expect("count exceeds i64::MAX");
    Ok(Value::Int(count_i64))
}

/// Implements Python's `bytes.find(sub[, start[, end]])` method.
///
/// Returns the lowest index where the subsequence is found, or -1 if not found.
fn bytes_find<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let (sub, range) = parse_bytes_sub_args("bytes.find", bytes, args, vm)?;
    let Some((start, end)) = range else {
        // `start` past `end` finds nothing: `b'abc'.find(b'', 4) == -1`
        return Ok(Value::Int(-1));
    };

    let slice = &bytes.get(vm.heap)[start..end];
    let result = if sub.is_empty() {
        // Empty subsequence: always found at start position
        Some(0)
    } else {
        find_subsequence(slice, &sub, vm.heap)?
    };

    let idx = match result {
        Some(i) => i64::try_from(start + i).expect("index exceeds i64::MAX"),
        None => -1,
    };
    Ok(Value::Int(idx))
}

/// Implements Python's `bytes.index(sub[, start[, end]])` method.
///
/// Like find(), but raises ValueError if the subsequence is not found.
fn bytes_index<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let (sub, range) = parse_bytes_sub_args("bytes.index", bytes, args, vm)?;
    let Some((start, end)) = range else {
        // `start` past `end` finds nothing: `b'abc'.index(b'', 4)` raises `ValueError`
        return Err(ExcType::value_error_subsequence_not_found());
    };

    let slice = &bytes.get(vm.heap)[start..end];
    let result = if sub.is_empty() {
        // Empty subsequence: always found at start position
        Some(0)
    } else {
        find_subsequence(slice, &sub, vm.heap)?
    };

    match result {
        Some(i) => {
            let idx = i64::try_from(start + i).expect("index exceeds i64::MAX");
            Ok(Value::Int(idx))
        }
        None => Err(ExcType::value_error_subsequence_not_found()),
    }
}

/// Implements Python's `bytes.startswith(prefix[, start[, end]])` method.
///
/// Returns True if bytes starts with the specified prefix.
/// Accepts bytes or a tuple of bytes as prefix. If a tuple is given, returns True
/// if any of the prefixes match.
fn bytes_startswith<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let (prefix_arg, range) = parse_bytes_prefix_suffix_args("bytes.startswith", bytes, args, vm)?;
    let Some((start, end)) = range else {
        // `start` past `end` matches nothing: `b'abc'.startswith(b'', 4) == False`
        return Ok(Value::Bool(false));
    };

    let slice = &bytes.get(vm.heap)[start..end];
    let result = match prefix_arg {
        PrefixSuffixArg::Single(prefix_bytes) => slice.starts_with(&prefix_bytes),
        PrefixSuffixArg::Multiple(prefixes) => prefixes.iter().any(|p| slice.starts_with(p)),
    };
    Ok(Value::Bool(result))
}

/// Implements Python's `bytes.endswith(suffix[, start[, end]])` method.
///
/// Returns True if bytes ends with the specified suffix.
/// Accepts bytes or a tuple of bytes as suffix. If a tuple is given, returns True
/// if any of the suffixes match.
fn bytes_endswith<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let (suffix_arg, range) = parse_bytes_prefix_suffix_args("bytes.endswith", bytes, args, vm)?;
    let Some((start, end)) = range else {
        // `start` past `end` matches nothing: `b'abc'.endswith(b'', 4) == False`
        return Ok(Value::Bool(false));
    };

    let slice = &bytes.get(vm.heap)[start..end];
    let result = match suffix_arg {
        PrefixSuffixArg::Single(suffix_bytes) => slice.ends_with(&suffix_bytes),
        PrefixSuffixArg::Multiple(suffixes) => suffixes.iter().any(|s| slice.ends_with(s)),
    };
    Ok(Value::Bool(result))
}

/// Argument type for prefix/suffix matching methods.
///
/// Represents either a single bytes value or a tuple of bytes values
/// for matching in startswith/endswith.
enum PrefixSuffixArg {
    /// A single bytes value to match
    Single(Vec<u8>),
    /// Multiple bytes values to match (from a tuple)
    Multiple(Vec<Vec<u8>>),
}

/// Parses arguments for bytes.startswith/endswith methods.
///
/// Returns the prefix/suffix_arg and the `(start, end)` range to match in, or
/// `None` for a `start` past `end`, where nothing matches (see [`super::slice::search_range`]).
/// The prefix/suffix_arg can be a single bytes value or a tuple of bytes values.
fn parse_bytes_prefix_suffix_args<'h>(
    method: &str,
    bytes: &impl HeapView<'h, [u8]>,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<(PrefixSuffixArg, SearchRange)> {
    let pos = args.into_pos_only(method, vm.heap)?;
    defer_drop!(pos, vm);

    match pos.as_slice() {
        [prefix_value, bounds @ ..] if bounds.len() <= 2 => {
            let range = search_range_with_len(bounds.first(), bounds.get(1), |vm| bytes.get(vm.heap).len(), vm)?;
            let prefix = extract_bytes_for_prefix_suffix(prefix_value, method, vm)?;
            Ok((prefix, range))
        }
        [] => Err(ExcType::type_error_at_least(method, 1, 0)),
        _ => Err(ExcType::type_error_at_most(method, 3, pos.len())),
    }
}

/// Extracts bytes (or tuple of bytes) for startswith/endswith methods.
///
/// Returns `PrefixSuffixArg::Single` for a single bytes value, or
/// `PrefixSuffixArg::Multiple` for a tuple of bytes values.
fn extract_bytes_for_prefix_suffix(value: &Value, method: &str, vm: &VM<'_>) -> RunResult<PrefixSuffixArg> {
    // Extract the method name (e.g., "startswith" from "bytes.startswith")
    let method_name = method.strip_prefix("bytes.").unwrap_or(method);

    match value.py_value(vm) {
        PyValue::Bytes(bytes) => Ok(PrefixSuffixArg::Single(bytes.as_slice(vm).to_vec())),
        PyValue::Str(_) => Err(ExcType::type_error(format!(
            "{method_name} first arg must be bytes or a tuple of bytes, not str"
        ))),
        PyValue::Tuple(tuple) => {
            // Extract each element as bytes
            let items = tuple.get(vm.heap).as_slice();
            let mut prefixes = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                if let Ok(b) = extract_single_bytes_for_prefix_suffix(item, vm) {
                    prefixes.push(b);
                } else {
                    let item_type = item.py_type_name(vm);
                    return Err(ExcType::type_error(format!(
                        "{method_name} first arg must be bytes or a tuple of bytes, \
                         not tuple containing {item_type} at index {i}"
                    )));
                }
            }
            Ok(PrefixSuffixArg::Multiple(prefixes))
        }
        _ => Err(ExcType::type_error(format!(
            "{method_name} first arg must be bytes or a tuple of bytes, not {}",
            value.py_type_name(vm)
        ))),
    }
}

/// Extracts a single bytes value for tuple element in startswith/endswith.
fn extract_single_bytes_for_prefix_suffix(value: &Value, vm: &VM<'_>) -> RunResult<Vec<u8>> {
    match value.py_value(vm) {
        PyValue::Bytes(bytes) => Ok(bytes.as_slice(vm).to_vec()),
        PyValue::Str(_) => Err(ExcType::type_error("expected bytes, not str")),
        _ => Err(ExcType::type_error("expected bytes")),
    }
}

/// Extracts bytes from a Value (bytes only, NOT str - matches CPython behavior).
///
/// CPython raises `TypeError: a bytes-like object is required, not 'str'` when
/// a str is passed to bytes methods like find, count, index, startswith, endswith.
fn extract_bytes_only<'a>(value: &Value, vm: &'a VM<'_>) -> RunResult<&'a [u8]> {
    match value {
        Value::InternBytes(id) => Ok(vm.interns.get_bytes(*id)),
        Value::InternString(_) | Value::InlineString(_) => {
            Err(ExcType::type_error("a bytes-like object is required, not 'str'"))
        }
        Value::Ref(id) => match vm.heap.get(*id) {
            HeapData::Bytes(b) => Ok(b.as_slice()),
            HeapData::ByteArray(b) => Ok(b.as_slice()),
            HeapData::Str(_) => Err(ExcType::type_error("a bytes-like object is required, not 'str'")),
            _ => Err(ExcType::type_error("a bytes-like object is required")),
        },
        _ => Err(ExcType::type_error("a bytes-like object is required")),
    }
}

/// Snapshots a bytes-like argument while its owner remains live, budgeting the extra buffer first.
fn copy_bytes_argument(value: &Value, vm: &VM<'_>) -> RunResult<Vec<u8>> {
    let bytes = extract_bytes_only(value, vm)?;
    copy_buffer(bytes, vm.heap)
}

/// Budgets a copy while its source is still live.
fn copy_buffer(bytes: &[u8], heap: &Heap) -> RunResult<Vec<u8>> {
    heap.tracker.check_allocation(bytes.len())?;
    Ok(bytes.to_vec())
}

/// Parses arguments for bytes.find/count/index methods.
///
/// Returns the subsequence and the `(start, end)` range to search, or `None`
/// for a `start` past `end`, where nothing is found (see [`super::slice::search_range`]).
fn parse_bytes_sub_args<'h>(
    method: &str,
    bytes: &impl HeapView<'h, [u8]>,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<(Vec<u8>, SearchRange)> {
    let pos = args.into_pos_only(method, vm.heap)?;
    defer_drop!(pos, vm);

    // The bounds convert before `sub` is inspected, as in CPython, whose parser
    // runs the index converters and leaves the buffer check to the function body.
    // A raising `__index__` bound then costs no copy; `pos` keeps `sub` alive.
    let (sub_value, range) = match pos.as_slice() {
        [sub_value, bounds @ ..] if bounds.len() <= 2 => (
            sub_value,
            search_range_with_len(bounds.first(), bounds.get(1), |vm| bytes.get(vm.heap).len(), vm)?,
        ),
        [] => return Err(ExcType::type_error_at_least(method, 1, 0)),
        _ => return Err(ExcType::type_error_at_most(method, 3, pos.len())),
    };
    let sub = copy_bytes_argument(sub_value, vm)?;
    Ok((sub, range))
}

// =============================================================================
// Simple transformations (no arguments)
// =============================================================================

/// Implements Python's `bytes.lower()` method.
///
/// Returns a copy of the bytes with all ASCII uppercase characters converted to lowercase.
fn bytes_lower<'h>(bytes: &impl HeapView<'h, [u8]>, vm: &mut VM<'h>) -> RunResult<Value> {
    let bytes = bytes.get(vm.heap);
    vm.heap.tracker.check_allocation(bytes.len())?;
    let result: Vec<u8> = bytes.iter().map(|&b| b.to_ascii_lowercase()).collect();
    Ok(allocate_bytes(result, vm.heap))
}

/// Implements Python's `bytes.upper()` method.
///
/// Returns a copy of the bytes with all ASCII lowercase characters converted to uppercase.
fn bytes_upper<'h>(bytes: &impl HeapView<'h, [u8]>, vm: &mut VM<'h>) -> RunResult<Value> {
    let bytes = bytes.get(vm.heap);
    vm.heap.tracker.check_allocation(bytes.len())?;
    let result: Vec<u8> = bytes.iter().map(|&b| b.to_ascii_uppercase()).collect();
    Ok(allocate_bytes(result, vm.heap))
}

/// Implements Python's `bytes.capitalize()` method.
///
/// Returns a copy of the bytes with the first byte capitalized (if ASCII) and
/// the rest lowercased.
fn bytes_capitalize<'h>(bytes: &impl HeapView<'h, [u8]>, vm: &mut VM<'h>) -> RunResult<Value> {
    let bytes = bytes.get(vm.heap);
    vm.heap.tracker.check_allocation(bytes.len())?;
    let mut result = Vec::with_capacity(bytes.len());
    if let Some((&first, rest)) = bytes.split_first() {
        result.push(first.to_ascii_uppercase());
        for &b in rest {
            result.push(b.to_ascii_lowercase());
        }
    }
    Ok(allocate_bytes(result, vm.heap))
}

/// Implements Python's `bytes.title()` method.
///
/// Returns a titlecased version of the bytes where words start with an uppercase
/// ASCII character and the remaining characters are lowercase.
fn bytes_title<'h>(bytes: &impl HeapView<'h, [u8]>, vm: &mut VM<'h>) -> RunResult<Value> {
    let bytes = bytes.get(vm.heap);
    vm.heap.tracker.check_allocation(bytes.len())?;
    let mut result = Vec::with_capacity(bytes.len());
    let mut prev_is_cased = false;

    for &b in bytes {
        if prev_is_cased {
            result.push(b.to_ascii_lowercase());
        } else {
            result.push(b.to_ascii_uppercase());
        }
        prev_is_cased = b.is_ascii_alphabetic();
    }

    Ok(allocate_bytes(result, vm.heap))
}

/// Implements Python's `bytes.swapcase()` method.
///
/// Returns a copy of the bytes with ASCII uppercase characters converted to
/// lowercase and vice versa.
fn bytes_swapcase<'h>(bytes: &impl HeapView<'h, [u8]>, vm: &mut VM<'h>) -> RunResult<Value> {
    let bytes = bytes.get(vm.heap);
    vm.heap.tracker.check_allocation(bytes.len())?;
    let result: Vec<u8> = bytes
        .iter()
        .map(|&b| {
            if b.is_ascii_uppercase() {
                b.to_ascii_lowercase()
            } else if b.is_ascii_lowercase() {
                b.to_ascii_uppercase()
            } else {
                b
            }
        })
        .collect();
    Ok(allocate_bytes(result, vm.heap))
}

// =============================================================================
// Predicate methods (no arguments, return bool)
// =============================================================================

/// Implements Python's `bytes.isalpha()` method.
///
/// Returns True if all bytes in the bytes are ASCII letters and there is at least one byte.
fn bytes_isalpha(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.iter().all(|&b| b.is_ascii_alphabetic())
}

/// Implements Python's `bytes.isdigit()` method.
///
/// Returns True if all bytes in the bytes are ASCII digits and there is at least one byte.
fn bytes_isdigit(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.iter().all(|&b| b.is_ascii_digit())
}

/// Implements Python's `bytes.isalnum()` method.
///
/// Returns True if all bytes in the bytes are ASCII alphanumeric and there is at least one byte.
fn bytes_isalnum(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.iter().all(|&b| b.is_ascii_alphanumeric())
}

/// Implements Python's `bytes.isspace()` method.
///
/// Returns True if all bytes in the bytes are ASCII whitespace and there is at least one byte.
fn bytes_isspace(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.iter().all(|&b| is_py_whitespace(b))
}

/// Implements Python's `bytes.islower()` method.
///
/// Returns True if all cased bytes are lowercase and there is at least one cased byte.
fn bytes_islower(bytes: &[u8]) -> bool {
    let mut has_cased = false;
    for &b in bytes {
        if b.is_ascii_uppercase() {
            return false;
        }
        if b.is_ascii_lowercase() {
            has_cased = true;
        }
    }
    has_cased
}

/// Implements Python's `bytes.isupper()` method.
///
/// Returns True if all cased bytes are uppercase and there is at least one cased byte.
fn bytes_isupper(bytes: &[u8]) -> bool {
    let mut has_cased = false;
    for &b in bytes {
        if b.is_ascii_lowercase() {
            return false;
        }
        if b.is_ascii_uppercase() {
            has_cased = true;
        }
    }
    has_cased
}

/// Implements Python's `bytes.istitle()` method.
///
/// Returns True if the bytes are titlecased: uppercase characters follow
/// uncased characters and lowercase characters follow cased characters.
fn bytes_istitle(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }

    let mut prev_cased = false;
    let mut has_cased = false;

    for &b in bytes {
        if b.is_ascii_uppercase() {
            if prev_cased {
                return false;
            }
            prev_cased = true;
            has_cased = true;
        } else if b.is_ascii_lowercase() {
            if !prev_cased {
                return false;
            }
            prev_cased = true;
            has_cased = true;
        } else {
            prev_cased = false;
        }
    }

    has_cased
}

// =============================================================================
// Search methods
// ======================================================================
/// Implements Python's `bytes.rfind(sub[, start[, end]])` method.
///
/// Returns the highest index where the subsequence is found, or -1 if not found.
fn bytes_rfind<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let (sub, range) = parse_bytes_sub_args("bytes.rfind", bytes, args, vm)?;
    let Some((start, end)) = range else {
        // `start` past `end` finds nothing: `b'abc'.rfind(b'', 4) == -1`
        return Ok(Value::Int(-1));
    };

    let slice = &bytes.get(vm.heap)[start..end];
    let result = if sub.is_empty() {
        // Empty subsequence: always found at end position
        Some(slice.len())
    } else {
        rfind_subsequence(slice, &sub, vm.heap)?
    };

    let idx = match result {
        Some(i) => i64::try_from(start + i).expect("index exceeds i64::MAX"),
        None => -1,
    };
    Ok(Value::Int(idx))
}

/// Implements Python's `bytes.rindex(sub[, start[, end]])` method.
///
/// Like rfind(), but raises ValueError if the subsequence is not found.
fn bytes_rindex<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let (sub, range) = parse_bytes_sub_args("bytes.rindex", bytes, args, vm)?;
    let Some((start, end)) = range else {
        // `start` past `end` finds nothing: `b'abc'.rindex(b'', 4)` raises `ValueError`
        return Err(ExcType::value_error_subsequence_not_found());
    };

    let slice = &bytes.get(vm.heap)[start..end];
    let result = if sub.is_empty() {
        Some(slice.len())
    } else {
        rfind_subsequence(slice, &sub, vm.heap)?
    };

    match result {
        Some(i) => {
            let idx = i64::try_from(start + i).expect("index exceeds i64::MAX");
            Ok(Value::Int(idx))
        }
        None => Err(ExcType::value_error_subsequence_not_found()),
    }
}

// =============================================================================
// Strip/trim methods
// ======================================================================
/// Implements Python's `bytes.strip([chars])` method.
///
/// Returns a copy of the bytes with leading and trailing bytes removed.
/// If chars is not specified, ASCII whitespace bytes are removed.
fn bytes_strip<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let value = args.get_zero_one_arg("bytes.strip", vm.heap)?;
    defer_drop!(value, vm);
    let result = match value {
        None | Some(Value::None) => bytes_strip_whitespace_both(bytes.get(vm.heap)),
        Some(v) => bytes_strip_both(bytes.get(vm.heap), extract_bytes_only(v, vm)?),
    };
    Ok(allocate_bytes(copy_buffer(result, vm.heap)?, vm.heap))
}

/// Implements Python's `bytes.lstrip([chars])` method.
///
/// Returns a copy of the bytes with leading bytes removed.
fn bytes_lstrip<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let value = args.get_zero_one_arg("bytes.lstrip", vm.heap)?;
    defer_drop!(value, vm);
    let result = match value {
        None | Some(Value::None) => bytes_strip_whitespace_start(bytes.get(vm.heap)),
        Some(v) => bytes_strip_start(bytes.get(vm.heap), extract_bytes_only(v, vm)?),
    };
    Ok(allocate_bytes(copy_buffer(result, vm.heap)?, vm.heap))
}

/// Implements Python's `bytes.rstrip([chars])` method.
///
/// Returns a copy of the bytes with trailing bytes removed.
fn bytes_rstrip<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let value = args.get_zero_one_arg("bytes.rstrip", vm.heap)?;
    defer_drop!(value, vm);
    let result = match value {
        None | Some(Value::None) => bytes_strip_whitespace_end(bytes.get(vm.heap)),
        Some(v) => bytes_strip_end(bytes.get(vm.heap), extract_bytes_only(v, vm)?),
    };
    Ok(allocate_bytes(copy_buffer(result, vm.heap)?, vm.heap))
}

/// Strips bytes in `chars` from both ends of the byte slice.
fn bytes_strip_both<'a>(bytes: &'a [u8], chars: &[u8]) -> &'a [u8] {
    let start = bytes.iter().position(|b| !chars.contains(b)).unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !chars.contains(b))
        .map_or(start, |pos| pos + 1);
    &bytes[start..end]
}

/// Strips bytes in `chars` from the start of the byte slice.
fn bytes_strip_start<'a>(bytes: &'a [u8], chars: &[u8]) -> &'a [u8] {
    let start = bytes.iter().position(|b| !chars.contains(b)).unwrap_or(bytes.len());
    &bytes[start..]
}

/// Strips bytes in `chars` from the end of the byte slice.
fn bytes_strip_end<'a>(bytes: &'a [u8], chars: &[u8]) -> &'a [u8] {
    let end = bytes.iter().rposition(|b| !chars.contains(b)).map_or(0, |pos| pos + 1);
    &bytes[..end]
}

/// Strips ASCII whitespace from both ends of the byte slice.
fn bytes_strip_whitespace_both(bytes: &[u8]) -> &[u8] {
    let start = bytes.iter().position(|b| !is_py_whitespace(*b)).unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !is_py_whitespace(*b))
        .map_or(start, |pos| pos + 1);
    &bytes[start..end]
}

/// Strips ASCII whitespace from the start of the byte slice.
fn bytes_strip_whitespace_start(bytes: &[u8]) -> &[u8] {
    let start = bytes.iter().position(|b| !is_py_whitespace(*b)).unwrap_or(bytes.len());
    &bytes[start..]
}

/// Strips ASCII whitespace from the end of the byte slice.
fn bytes_strip_whitespace_end(bytes: &[u8]) -> &[u8] {
    let end = bytes
        .iter()
        .rposition(|b| !is_py_whitespace(*b))
        .map_or(0, |pos| pos + 1);
    &bytes[..end]
}

/// Implements Python's `bytes.removeprefix(prefix)` method.
///
/// If the bytes start with the prefix, return bytes[len(prefix):].
/// Otherwise, return a copy of the original bytes.
fn bytes_removeprefix<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let prefix_value = args.get_one_arg("bytes.removeprefix", vm.heap)?;
    defer_drop!(prefix_value, vm);
    let prefix = extract_bytes_only(prefix_value, vm)?;

    let bytes = bytes.get(vm.heap);
    let result = if bytes.starts_with(prefix) {
        &bytes[prefix.len()..]
    } else {
        bytes
    };
    Ok(allocate_bytes(copy_buffer(result, vm.heap)?, vm.heap))
}

/// Implements Python's `bytes.removesuffix(suffix)` method.
///
/// If the bytes end with the suffix, return bytes[:-len(suffix)].
/// Otherwise, return a copy of the original bytes.
fn bytes_removesuffix<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let suffix_value = args.get_one_arg("bytes.removesuffix", vm.heap)?;
    defer_drop!(suffix_value, vm);
    let suffix = extract_bytes_only(suffix_value, vm)?;

    let bytes = bytes.get(vm.heap);
    let result = if bytes.ends_with(suffix) && !suffix.is_empty() {
        &bytes[..bytes.len() - suffix.len()]
    } else {
        bytes
    };
    Ok(allocate_bytes(copy_buffer(result, vm.heap)?, vm.heap))
}

// =============================================================================
// Split methods
// ======================================================================
/// Implements Python's `bytes.split([sep[, maxsplit]])` method.
///
/// Returns a list of the bytes split by the separator.
fn bytes_split<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let BytesSplitArgs { sep, maxsplit } = BytesSplitArgs::from_args(args, vm)?;
    let (sep, maxsplit) = coerce_bytes_split_args(sep, maxsplit, vm)?;

    // Guarded before the subject borrow, so a limit error mid-loop releases the pieces built so far.
    let mut items_guard = DropGuard::new(Vec::new(), vm);
    let (list_items, vm) = items_guard.as_parts_mut();
    let bytes = bytes.get(vm.heap);
    let parts: Vec<&[u8]> = match &sep {
        Some(sep) => {
            if sep.is_empty() {
                return Err(ExcType::value_error_empty_separator());
            }
            if maxsplit < 0 {
                bytes_split_by_seq(bytes, sep, vm.heap)?
            } else {
                let max = usize::try_from(maxsplit).unwrap_or(usize::MAX);
                bytes_splitn_by_seq(bytes, sep, max + 1, vm.heap)?
            }
        }
        None => {
            if maxsplit < 0 {
                bytes_split_whitespace(bytes, &vm.heap.tracker)?
            } else {
                let max = usize::try_from(maxsplit).unwrap_or(usize::MAX);
                bytes_splitn_whitespace(bytes, max, &vm.heap.tracker)?
            }
        }
    };

    vm.heap
        .tracker
        .check_allocation(parts.len().saturating_mul(VALUE_SIZE))?;
    // `with_capacity` allocates directly; `reserve` on the empty guarded `Vec` takes the grow path.
    *list_items = Vec::with_capacity(parts.len());
    for (i, part) in parts.into_iter().enumerate() {
        vm.heap.tracker.check_memory_time_every(i)?;
        list_items.push(allocate_bytes(copy_buffer(part, vm.heap)?, vm.heap));
    }

    let (list_items, vm) = items_guard.into_parts();
    let list = List::new(list_items);
    Ok(Value::allocate(list, vm.heap))
}

/// Implements Python's `bytes.rsplit([sep[, maxsplit]])` method.
///
/// Returns a list of the bytes split by the separator, splitting from the right.
fn bytes_rsplit<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let BytesRsplitArgs { sep, maxsplit } = BytesRsplitArgs::from_args(args, vm)?;
    let (sep, maxsplit) = coerce_bytes_split_args(sep, maxsplit, vm)?;

    // Guarded before the subject borrow, so a limit error mid-loop releases the pieces built so far.
    let mut items_guard = DropGuard::new(Vec::new(), vm);
    let (list_items, vm) = items_guard.as_parts_mut();
    let bytes = bytes.get(vm.heap);
    let parts: Vec<&[u8]> = match &sep {
        Some(sep) => {
            if sep.is_empty() {
                return Err(ExcType::value_error_empty_separator());
            }
            if maxsplit < 0 {
                // From the right even when unlimited: overlapping matches pair up differently.
                bytes_rsplitn_by_seq(bytes, sep, usize::MAX, vm.heap)?
            } else {
                let max = usize::try_from(maxsplit).unwrap_or(usize::MAX);
                bytes_rsplitn_by_seq(bytes, sep, max + 1, vm.heap)?
            }
        }
        None => {
            if maxsplit < 0 {
                bytes_split_whitespace(bytes, &vm.heap.tracker)?
            } else {
                let max = usize::try_from(maxsplit).unwrap_or(usize::MAX);
                bytes_rsplitn_whitespace(bytes, max, &vm.heap.tracker)?
            }
        }
    };

    vm.heap
        .tracker
        .check_allocation(parts.len().saturating_mul(VALUE_SIZE))?;
    // `with_capacity` allocates directly; `reserve` on the empty guarded `Vec` takes the grow path.
    *list_items = Vec::with_capacity(parts.len());
    for (i, part) in parts.into_iter().enumerate() {
        vm.heap.tracker.check_memory_time_every(i)?;
        list_items.push(allocate_bytes(copy_buffer(part, vm.heap)?, vm.heap));
    }

    let (list_items, vm) = items_guard.into_parts();
    let list = List::new(list_items);
    Ok(Value::allocate(list, vm.heap))
}

/// Coerces extracted `sep` / `maxsplit` `Value`s into the runtime shape used
/// by `bytes.split` / `bytes.rsplit`.
///
/// `sep = None` is the documented "no separator" sentinel (split on
/// runs of whitespace); any other value must be a bytes-like via
/// `extract_bytes_only`. `maxsplit` is read as an `i64`. Both arguments are
/// dropped on every path so refcounts stay balanced.
fn coerce_bytes_split_args(sep: Value, maxsplit: Value, vm: &mut VM<'_>) -> RunResult<(Option<Vec<u8>>, i64)> {
    defer_drop!(sep, vm);
    defer_drop!(maxsplit, vm);
    // `maxsplit` converts first, as in CPython's clinic, which reads it while
    // `sep` is still an unchecked object — a raising `__index__` costs no copy.
    let maxsplit_int = maxsplit.as_int(vm)?;
    let sep = match sep {
        Value::None => None,
        _ => Some(copy_bytes_argument(sep, vm)?),
    };
    Ok((sep, maxsplit_int))
}

/// Argument shape for `bytes.split(sep=None, maxsplit=-1)`.
#[derive(FromArgs)]
#[from_args(name = "split")]
struct BytesSplitArgs {
    #[from_args(default = Value::None)]
    sep: Value,
    #[from_args(default = Value::Int(-1))]
    maxsplit: Value,
}

/// Argument shape for `bytes.rsplit(sep=None, maxsplit=-1)`.
#[derive(FromArgs)]
#[from_args(name = "rsplit")]
struct BytesRsplitArgs {
    #[from_args(default = Value::None)]
    sep: Value,
    #[from_args(default = Value::Int(-1))]
    maxsplit: Value,
}

/// Splits bytes by a separator sequence.
fn bytes_split_by_seq<'a>(bytes: &'a [u8], sep: &[u8], heap: &Heap) -> Result<Vec<&'a [u8]>, ResourceError> {
    let Some(finder) = finder_for(sep, bytes) else {
        return Ok(vec![bytes]);
    };
    let mut parts = Vec::new();
    let mut start = 0;

    while let Some(pos) = find_with(&finder, &bytes[start..], heap)? {
        push_checked(&mut parts, &bytes[start..start + pos], &heap.tracker)?;
        start = start + pos + sep.len();
    }
    push_checked(&mut parts, &bytes[start..], &heap.tracker)?;

    Ok(parts)
}

/// Splits bytes by a separator sequence, returning at most n parts.
fn bytes_splitn_by_seq<'a>(bytes: &'a [u8], sep: &[u8], n: usize, heap: &Heap) -> Result<Vec<&'a [u8]>, ResourceError> {
    // `maxsplit=0` (`n == 1`) permits no splits, so return before `finder_for`
    // preprocesses the separator — that runs ahead of any `check_time()`.
    if n <= 1 {
        return Ok(vec![bytes]);
    }
    let Some(finder) = finder_for(sep, bytes) else {
        return Ok(vec![bytes]);
    };
    let mut parts = Vec::new();
    let mut start = 0;
    let mut count = 0;

    while count + 1 < n {
        if let Some(pos) = find_with(&finder, &bytes[start..], heap)? {
            push_checked(&mut parts, &bytes[start..start + pos], &heap.tracker)?;
            start = start + pos + sep.len();
            count += 1;
        } else {
            break;
        }
    }
    push_checked(&mut parts, &bytes[start..], &heap.tracker)?;

    Ok(parts)
}

/// Splits bytes by a separator sequence from the right, returning at most n parts.
fn bytes_rsplitn_by_seq<'a>(
    bytes: &'a [u8],
    sep: &[u8],
    n: usize,
    heap: &Heap,
) -> Result<Vec<&'a [u8]>, ResourceError> {
    // `maxsplit=0` (`n == 1`) permits no splits, so return before `rfinder_for`
    // preprocesses the separator — that runs ahead of any `check_time()`.
    if n <= 1 {
        return Ok(vec![bytes]);
    }
    let Some(finder) = rfinder_for(sep, bytes) else {
        return Ok(vec![bytes]);
    };
    let mut parts = Vec::new();
    let mut end = bytes.len();
    let mut count = 0;

    while count + 1 < n {
        if let Some(pos) = rfind_with(&finder, &bytes[..end], heap)? {
            push_checked(&mut parts, &bytes[pos + sep.len()..end], &heap.tracker)?;
            end = pos;
            count += 1;
        } else {
            break;
        }
    }
    push_checked(&mut parts, &bytes[..end], &heap.tracker)?;
    parts.reverse();

    Ok(parts)
}

/// Splits bytes by ASCII whitespace, filtering empty parts.
fn bytes_split_whitespace<'a>(bytes: &'a [u8], tracker: &ResourceTracker) -> Result<Vec<&'a [u8]>, ResourceError> {
    let mut parts = Vec::new();
    let mut start = None;

    for (i, &b) in bytes.iter().enumerate() {
        if is_py_whitespace(b) {
            if let Some(s) = start {
                push_checked(&mut parts, &bytes[s..i], tracker)?;
                start = None;
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }

    if let Some(s) = start {
        push_checked(&mut parts, &bytes[s..], tracker)?;
    }

    Ok(parts)
}

/// Splits bytes by ASCII whitespace, returning at most maxsplit+1 parts.
fn bytes_splitn_whitespace<'a>(
    bytes: &'a [u8],
    maxsplit: usize,
    tracker: &ResourceTracker,
) -> Result<Vec<&'a [u8]>, ResourceError> {
    let mut parts = Vec::new();
    let mut start = None;
    let mut count = 0;

    let trimmed = bytes_strip_whitespace_start(bytes);
    let offset = bytes.len() - trimmed.len();

    for (i, &b) in trimmed.iter().enumerate() {
        if is_py_whitespace(b) {
            if let Some(s) = start
                && count < maxsplit
            {
                push_checked(&mut parts, &bytes[offset + s..offset + i], tracker)?;
                count += 1;
                start = None;
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }

    if let Some(s) = start {
        push_checked(&mut parts, &bytes[offset + s..], tracker)?;
    }

    Ok(parts)
}

/// Splits bytes by ASCII whitespace from the right, returning at most maxsplit+1 parts.
fn bytes_rsplitn_whitespace<'a>(
    bytes: &'a [u8],
    maxsplit: usize,
    tracker: &ResourceTracker,
) -> Result<Vec<&'a [u8]>, ResourceError> {
    let mut parts = Vec::new();
    let mut end = None;
    let mut count = 0;

    let trimmed = bytes_strip_whitespace_end(bytes);

    for i in (0..trimmed.len()).rev() {
        let b = trimmed[i];
        if is_py_whitespace(b) {
            if let Some(e) = end
                && count < maxsplit
            {
                push_checked(&mut parts, &trimmed[i + 1..e], tracker)?;
                count += 1;
                end = None;
            }
        } else if end.is_none() {
            end = Some(i + 1);
        }
    }

    if let Some(e) = end {
        push_checked(&mut parts, &trimmed[..e], tracker)?;
    }

    parts.reverse();
    Ok(parts)
}

/// Implements Python's `bytes.splitlines([keepends])` method.
///
/// Returns a list of the lines in the bytes, breaking at line boundaries.
fn bytes_splitlines<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let keepends = parse_bytes_splitlines_args(args, vm)?;

    let lines = Vec::new();
    let mut lines_guard = DropGuard::new(lines, vm);
    let (lines, vm) = lines_guard.as_parts_mut();
    let mut start = 0;
    let bytes = bytes.get(vm.heap);
    let len = bytes.len();

    while start < len {
        vm.heap.tracker.check_memory_time_every(lines.len())?;

        let mut end = start;
        let mut line_end = start;

        while end < len {
            match bytes[end] {
                b'\n' => {
                    line_end = end;
                    end += 1;
                    break;
                }
                b'\r' => {
                    line_end = end;
                    end += 1;
                    if end < len && bytes[end] == b'\n' {
                        end += 1;
                    }
                    break;
                }
                _ => {
                    end += 1;
                    line_end = end;
                }
            }
        }

        let line = if keepends {
            &bytes[start..end]
        } else {
            &bytes[start..line_end]
        };
        let line = copy_buffer(line, vm.heap)?;
        vm.heap
            .tracker
            .check_growth(lines.len(), lines.capacity(), VALUE_SIZE)?;
        lines.push(allocate_bytes(line, vm.heap));
        start = end;
    }

    let (lines, vm) = lines_guard.into_parts();
    let list = List::new(lines);
    Ok(Value::allocate(list, vm.heap))
}

/// Parses arguments for bytes.splitlines method.
fn parse_bytes_splitlines_args(args: ArgValues, vm: &mut VM<'_>) -> RunResult<bool> {
    let BytesSplitlinesArgs { keepends } = BytesSplitlinesArgs::from_args(args, vm)?;
    let result = match keepends {
        None => false,
        Some(v) => {
            let result = v.py_bool(vm);
            v.drop_with(vm.heap);
            result?
        }
    };
    Ok(result)
}

/// Argument shape for `bytes.splitlines(keepends=False)`. CPython evaluates
/// `keepends` for truthiness rather than strict-typing, so the field stays as
/// a raw `Value` for `py_bool` to inspect.
#[derive(FromArgs)]
#[from_args(name = "splitlines")]
struct BytesSplitlinesArgs {
    #[from_args(default)]
    keepends: Option<Value>,
}

/// Implements Python's `bytes.partition(sep)` method.
///
/// Splits the bytes at the first occurrence of sep, and returns a 3-tuple.
fn bytes_partition<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let sep_value = args.get_one_arg("bytes.partition", vm.heap)?;
    defer_drop!(sep_value, vm);
    let sep = extract_bytes_only(sep_value, vm)?;

    if sep.is_empty() {
        return Err(ExcType::value_error_empty_separator());
    }

    let bytes = bytes.get(vm.heap);
    vm.heap.tracker.check_allocation(bytes.len())?;
    let (before, sep_found, after) = match find_subsequence(bytes, sep, vm.heap)? {
        Some(pos) => (bytes[..pos].to_vec(), sep.to_vec(), bytes[pos + sep.len()..].to_vec()),
        None => (bytes.to_vec(), Vec::new(), Vec::new()),
    };

    let before_val = allocate_bytes(before, vm.heap);
    let sep_val = allocate_bytes(sep_found, vm.heap);
    let after_val = allocate_bytes(after, vm.heap);

    Ok(super::allocate_tuple(
        smallvec![before_val, sep_val, after_val],
        vm.heap,
    ))
}

/// Implements Python's `bytes.rpartition(sep)` method.
///
/// Splits the bytes at the last occurrence of sep, and returns a 3-tuple.
fn bytes_rpartition<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let sep_value = args.get_one_arg("bytes.rpartition", vm.heap)?;
    defer_drop!(sep_value, vm);
    let sep = extract_bytes_only(sep_value, vm)?;

    if sep.is_empty() {
        return Err(ExcType::value_error_empty_separator());
    }

    let bytes = bytes.get(vm.heap);
    vm.heap.tracker.check_allocation(bytes.len())?;
    let (before, sep_found, after) = match rfind_subsequence(bytes, sep, vm.heap)? {
        Some(pos) => (bytes[..pos].to_vec(), sep.to_vec(), bytes[pos + sep.len()..].to_vec()),
        None => (Vec::new(), Vec::new(), bytes.to_vec()),
    };

    let before_val = allocate_bytes(before, vm.heap);
    let sep_val = allocate_bytes(sep_found, vm.heap);
    let after_val = allocate_bytes(after, vm.heap);

    Ok(super::allocate_tuple(
        smallvec![before_val, sep_val, after_val],
        vm.heap,
    ))
}

// =============================================================================
// Replace/padding methods
// ======================================================================
/// Implements Python's `bytes.replace(old, new[, count])` method.
///
/// Returns a copy with all occurrences of old replaced by new.
fn bytes_replace<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let (old, new, count) = parse_bytes_replace_args("bytes.replace", args, vm)?;

    let bytes = bytes.get(vm.heap);

    check_replace_size(bytes.len(), old.len(), new.len(), count, &vm.heap.tracker)?;

    let result = if count < 0 {
        bytes_replace_all(bytes, &old, &new, vm.heap)?
    } else {
        let n = usize::try_from(count).unwrap_or(usize::MAX);
        bytes_replace_n(bytes, &old, &new, n, vm.heap)?
    };

    Ok(allocate_bytes(result, vm.heap))
}

/// Parses arguments for bytes.replace method.
fn parse_bytes_replace_args(_method: &str, args: ArgValues, vm: &mut VM<'_>) -> RunResult<(Vec<u8>, Vec<u8>, i64)> {
    let BytesReplaceArgs { old, new, count } = BytesReplaceArgs::from_args(args, vm)?;
    defer_drop!(old, vm);
    defer_drop!(new, vm);
    defer_drop!(count, vm);

    // Validate buffers before the count, but read their contents after its callback.
    extract_bytes_only(old, vm)?;
    extract_bytes_only(new, vm)?;
    let count_i = count.as_int(vm)?;
    let old_b = copy_bytes_argument(old, vm)?;
    let new_b = copy_bytes_argument(new, vm)?;
    Ok((old_b, new_b, count_i))
}

/// Argument shape for `bytes.replace(old, new, count=-1)`.
#[derive(FromArgs)]
#[from_args(name = "replace")]
struct BytesReplaceArgs {
    old: Value,
    new: Value,
    #[from_args(default = Value::Int(-1))]
    count: Value,
}

/// Replaces all occurrences of `old` with `new` in bytes.
///
/// Checks the time limits periodically during potentially long replacement
/// operations on large byte sequences.
fn bytes_replace_all(bytes: &[u8], old: &[u8], new: &[u8], heap: &Heap) -> Result<Vec<u8>, ResourceError> {
    if old.is_empty() {
        // Empty pattern: insert new before each byte and at the end
        let mut result = Vec::with_capacity(bytes.len() + new.len() * (bytes.len() + 1));
        for (i, &b) in bytes.iter().enumerate() {
            heap.tracker.check_memory_time_every(i)?;
            result.extend_from_slice(new);
            result.push(b);
        }
        result.extend_from_slice(new);
        Ok(result)
    } else if let Some(finder) = finder_for(old, bytes) {
        let mut result = Vec::new();
        let mut start = 0;
        let mut matches = 0usize;
        while let Some(pos) = find_with(&finder, &bytes[start..], heap)? {
            heap.tracker.check_memory_time_every(matches)?;
            matches += 1;
            result.extend_from_slice(&bytes[start..start + pos]);
            result.extend_from_slice(new);
            start = start + pos + old.len();
        }
        result.extend_from_slice(&bytes[start..]);
        Ok(result)
    } else {
        replace_nothing(bytes, heap)
    }
}

/// Copies `bytes` unchanged, for a `replace` that cannot match anything.
///
/// Polls before copying: the callers reaching here skip the scan loop, and
/// with it the `check_time()` it would have run first, so without this a
/// no-match `replace` over a large input would never touch the clock.
fn replace_nothing(bytes: &[u8], heap: &Heap) -> Result<Vec<u8>, ResourceError> {
    heap.tracker.check_time()?;
    Ok(bytes.to_vec())
}

/// Replaces at most n occurrences of `old` with `new` in bytes.
///
/// Checks the time limits periodically during potentially long replacement
/// operations on large byte sequences.
fn bytes_replace_n(bytes: &[u8], old: &[u8], new: &[u8], n: usize, heap: &Heap) -> Result<Vec<u8>, ResourceError> {
    // `count=0` permits no replacements, so return before `finder_for`
    // preprocesses `old` — that runs ahead of any `check_time()`.
    if n == 0 {
        return replace_nothing(bytes, heap);
    }
    if old.is_empty() {
        // Empty pattern: insert new before each byte (up to n times)
        let mut result = Vec::new();
        let mut count = 0;
        for (i, &b) in bytes.iter().enumerate() {
            heap.tracker.check_memory_time_every(i)?;
            if count < n {
                result.extend_from_slice(new);
                count += 1;
            }
            result.push(b);
        }
        if count < n {
            result.extend_from_slice(new);
        }
        Ok(result)
    } else if let Some(finder) = finder_for(old, bytes) {
        let mut result = Vec::new();
        let mut start = 0;
        let mut count = 0;
        while count < n {
            heap.tracker.check_memory_time_every(count)?;
            if let Some(pos) = find_with(&finder, &bytes[start..], heap)? {
                result.extend_from_slice(&bytes[start..start + pos]);
                result.extend_from_slice(new);
                start = start + pos + old.len();
                count += 1;
            } else {
                break;
            }
        }
        result.extend_from_slice(&bytes[start..]);
        Ok(result)
    } else {
        replace_nothing(bytes, heap)
    }
}

/// Implements Python's `bytes.center(width[, fillbyte])` method.
///
/// Returns centered in a bytes of length width.
fn bytes_center<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let (width, fillbyte) = parse_bytes_justify_args("bytes.center", args, vm)?;

    let bytes = bytes.get(vm.heap);
    let len = bytes.len();

    let result = if width <= len {
        copy_buffer(bytes, vm.heap)?
    } else {
        check_repeat_size(width, 1, &vm.heap.tracker)?;
        let total_pad = width - len;
        // CPython puts the odd fill unit on the left only when `width` is also odd.
        let left_pad = total_pad / 2 + (total_pad & width & 1);
        let right_pad = total_pad - left_pad;
        let mut result = Vec::with_capacity(width);
        for _ in 0..left_pad {
            result.push(fillbyte);
        }
        result.extend_from_slice(bytes);
        for _ in 0..right_pad {
            result.push(fillbyte);
        }
        result
    };

    Ok(allocate_bytes(result, vm.heap))
}

/// Implements Python's `bytes.ljust(width[, fillbyte])` method.
///
/// Returns left-justified in a bytes of length width.
fn bytes_ljust<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let (width, fillbyte) = parse_bytes_justify_args("bytes.ljust", args, vm)?;

    let bytes = bytes.get(vm.heap);
    let len = bytes.len();

    let result = if width <= len {
        copy_buffer(bytes, vm.heap)?
    } else {
        check_repeat_size(width, 1, &vm.heap.tracker)?;
        let pad = width - len;
        let mut result = Vec::with_capacity(width);
        result.extend_from_slice(bytes);
        for _ in 0..pad {
            result.push(fillbyte);
        }
        result
    };

    Ok(allocate_bytes(result, vm.heap))
}

/// Implements Python's `bytes.rjust(width[, fillbyte])` method.
///
/// Returns right-justified in a bytes of length width.
fn bytes_rjust<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let (width, fillbyte) = parse_bytes_justify_args("bytes.rjust", args, vm)?;

    let bytes = bytes.get(vm.heap);
    let len = bytes.len();

    let result = if width <= len {
        copy_buffer(bytes, vm.heap)?
    } else {
        check_repeat_size(width, 1, &vm.heap.tracker)?;
        let pad = width - len;
        let mut result = Vec::with_capacity(width);
        for _ in 0..pad {
            result.push(fillbyte);
        }
        result.extend_from_slice(bytes);
        result
    };

    Ok(allocate_bytes(result, vm.heap))
}

/// Parses arguments for bytes justify methods (center, ljust, rjust).
fn parse_bytes_justify_args(method: &str, args: ArgValues, vm: &mut VM<'_>) -> RunResult<(usize, u8)> {
    let pos = args.into_pos_only(method, vm.heap)?;
    defer_drop!(pos, vm);

    // Free functions rather than closures: `extract_width` needs `&mut VM` for a
    // user `__index__`, which cannot coexist with a second closure capturing the
    // same `vm` immutably.
    match pos.as_slice() {
        [width_value] => Ok((extract_justify_width(width_value, vm)?, b' ')),
        [width_value, fillbyte_value] => {
            // Width first, so its error wins for `center('x', 'y')` as in CPython.
            let width = extract_justify_width(width_value, vm)?;
            Ok((width, extract_justify_fill(method, fillbyte_value, vm)?))
        }
        [] => Err(ExcType::type_error_at_least(method, 1, 0)),
        _ => Err(ExcType::type_error_at_most(method, 2, pos.len())),
    }
}

/// Reads a justify method's `width`, clamping negatives to zero as CPython does.
fn extract_justify_width(value: &Value, vm: &mut VM<'_>) -> RunResult<usize> {
    let width = value.as_int(vm)?;
    Ok(if width < 0 {
        0
    } else {
        usize::try_from(width).unwrap_or(usize::MAX)
    })
}

/// Reads a justify method's `fillbyte`, which must be exactly one byte.
fn extract_justify_fill(method: &str, value: &Value, vm: &VM<'_>) -> RunResult<u8> {
    let fill_bytes = extract_bytes_only(value, vm)?;
    if fill_bytes.len() == 1 {
        Ok(fill_bytes[0])
    } else {
        Err(ExcType::type_error(format!(
            "{method}() argument 2 must be a byte string of length 1, not bytes of length {}",
            fill_bytes.len()
        )))
    }
}

/// Implements Python's `bytes.zfill(width)` method.
///
/// Returns a copy of the bytes left filled with ASCII '0' digits.
fn bytes_zfill<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let width_value = args.get_one_arg("bytes.zfill", vm.heap)?;
    defer_drop!(width_value, vm);
    let width_i64 = width_value.as_int(vm)?;

    let width = if width_i64 < 0 {
        0
    } else {
        usize::try_from(width_i64).unwrap_or(usize::MAX)
    };

    let bytes = bytes.get(vm.heap);
    let len = bytes.len();

    let result = if width <= len {
        copy_buffer(bytes, vm.heap)?
    } else {
        check_repeat_size(width, 1, &vm.heap.tracker)?;
        let pad = width - len;
        let mut result = Vec::with_capacity(width);

        // Handle sign prefix
        if !bytes.is_empty() && (bytes[0] == b'+' || bytes[0] == b'-') {
            result.push(bytes[0]);
            result.resize(pad + 1, b'0');
            result.extend_from_slice(&bytes[1..]);
        } else {
            result.resize(pad, b'0');
            result.extend_from_slice(bytes);
        }
        result
    };

    Ok(allocate_bytes(result, vm.heap))
}

/// Argument shape for `bytes.expandtabs(tabsize=8)`.
#[derive(FromArgs)]
#[from_args(name = "expandtabs", at_most_total)]
struct BytesExpandtabsArgs {
    #[from_args(default)]
    tabsize: Option<Value>,
}

/// Extracts a C `int`-bounded integer, matching CPython's clinic `int` converter.
fn extract_c_int_arg(value: &Value, vm: &mut VM<'_>) -> RunResult<i32> {
    let as_i64 = value.as_int_with_overflow(vm, ExcType::overflow_c_int)?;
    i32::try_from(as_i64).map_err(|_| ExcType::overflow_c_int())
}

/// Implements Python's `bytes.expandtabs(tabsize=8)` method.
fn bytes_expandtabs<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let BytesExpandtabsArgs { tabsize } = BytesExpandtabsArgs::from_args(args, vm)?;
    let tabsize = match tabsize {
        None => 8,
        Some(val) => {
            defer_drop!(val, vm);
            usize::try_from(extract_c_int_arg(val, vm)?).unwrap_or(0)
        }
    };

    let src = bytes.get(vm.heap);
    let mut result = Vec::new();
    let mut column: usize = 0;

    for (i, &b) in src.iter().enumerate() {
        vm.heap.tracker.check_time_every(i)?;
        if b == b'\t' {
            if tabsize > 0 {
                let spaces = tabsize - (column % tabsize);
                for _ in 0..spaces {
                    push_checked(&mut result, b' ', &vm.heap.tracker)?;
                }
                column = column.saturating_add(spaces);
            }
        } else {
            push_checked(&mut result, b, &vm.heap.tracker)?;
            if b == b'\n' || b == b'\r' {
                column = 0;
            } else {
                column = column.saturating_add(1);
            }
        }
    }

    Ok(allocate_bytes(result, vm.heap))
}

// =============================================================================
// Join method
// ======================================================================
/// Implements Python's `bytes.join(iterable)` method.
///
/// Joins elements of the iterable with the separator bytes.
fn bytes_join<'h>(separator: &impl HeapView<'h, [u8]>, iterable: Value, vm: &mut VM<'h>) -> RunResult<Value> {
    // Checked up front: a user `__iter__` can raise anything, and rewriting that
    // as "can only join an iterable" would hide it, resource errors included.
    if !iterable.py_is_iterable(vm) {
        iterable.drop_with(vm);
        return Err(ExcType::type_error_join_not_iterable());
    }
    // Iteration can mutate earlier bytearray items or the separator.
    let items: Vec<Value> = collect_owned_iterable(iterable, vm)?;
    defer_drop!(items, vm);
    let separator = separator.get(vm.heap);
    let mut size = separator.len().saturating_mul(items.len().saturating_sub(1));
    for (index, item) in items.iter().enumerate() {
        let bytes = item.as_buffer(vm).ok_or_else(|| {
            ExcType::type_error(format!(
                "sequence item {index}: expected a bytes-like object, {} found",
                item.py_type_name(vm)
            ))
        })?;
        size = size.saturating_add(bytes.len());
        vm.heap.tracker.check_time_every(index)?;
    }

    vm.heap.tracker.check_allocation(size)?;
    let mut result = Vec::with_capacity(size);
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            result.extend_from_slice(separator);
        }
        result.extend_from_slice(item.as_buffer(vm).expect("validated buffer"));
        vm.heap.tracker.check_time_every(index)?;
    }

    Ok(allocate_bytes(result, vm.heap))
}

// =============================================================================
// Hex method
// ======================================================================
/// Implements Python's `bytes.hex([sep[, bytes_per_sep]])` method.
///
/// Returns a string containing the hexadecimal representation of the bytes.
fn bytes_hex<'h>(bytes: &impl HeapView<'h, [u8]>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let (sep, bytes_per_sep) = parse_bytes_hex_args(args, vm)?;

    let bytes = bytes.get(vm.heap);
    let hex_chars: Vec<char> = bytes
        .iter()
        .flat_map(|b| {
            let hi = (b >> 4) & 0xf;
            let lo = b & 0xf;
            let hi_char = if hi < 10 {
                (b'0' + hi) as char
            } else {
                (b'a' + hi - 10) as char
            };
            let lo_char = if lo < 10 {
                (b'0' + lo) as char
            } else {
                (b'a' + lo - 10) as char
            };
            [hi_char, lo_char]
        })
        .collect();

    let result = if let Some(sep) = sep {
        if bytes_per_sep == 0 || bytes.is_empty() {
            hex_chars.iter().collect()
        } else {
            // Insert separator every `bytes_per_sep` bytes (2*bytes_per_sep hex chars).
            // `saturating_mul` guards against overflow when `bytes_per_sep == i64::MIN`,
            // whose `unsigned_abs()` is `2^63` and would wrap `* 2` to zero, triggering
            // a panic in `chunks(0)` below.
            let chars_per_group = usize::try_from(bytes_per_sep.unsigned_abs())
                .unwrap_or(usize::MAX)
                .saturating_mul(2);
            let mut result = String::new();

            if bytes_per_sep > 0 {
                // Positive: count from right, so partial group is at the START
                let total_len = hex_chars.len();
                let first_chunk_len = total_len % chars_per_group;
                let first_chunk_len = if first_chunk_len == 0 {
                    chars_per_group
                } else {
                    first_chunk_len
                };

                result.extend(&hex_chars[..first_chunk_len]);
                for chunk in hex_chars[first_chunk_len..].chunks(chars_per_group) {
                    result.push(sep);
                    result.extend(chunk);
                }
            } else {
                // Negative: count from left, so partial group is at the END
                for (i, chunk) in hex_chars.chunks(chars_per_group).enumerate() {
                    if i > 0 {
                        result.push(sep);
                    }
                    result.extend(chunk);
                }
            }
            result
        }
    } else {
        hex_chars.iter().collect()
    };

    Ok(Value::from_str(result, vm.heap))
}

/// Parses arguments for bytes.hex method.
fn parse_bytes_hex_args(args: ArgValues, vm: &mut VM<'_>) -> RunResult<(Option<char>, i64)> {
    let BytesHexArgs { sep, bytes_per_sep } = BytesHexArgs::from_args(args, vm)?;
    defer_drop!(sep, vm);
    defer_drop!(bytes_per_sep, vm);

    let Some(sep_value) = (match &sep {
        Value::None => None,
        v => Some(v),
    }) else {
        // CPython treats absent `sep` as "no separator", regardless of `bytes_per_sep`.
        return Ok((None, 1));
    };

    let sep_char = match sep_value.py_value(vm) {
        PyValue::Str(sep) => match sep.as_str(vm).as_bytes() {
            [b] if b.is_ascii() => *b as char,
            _ => {
                return Err(
                    SimpleException::new_msg(ExcType::ValueError, "sep must be a single ASCII character").into(),
                );
            }
        },
        PyValue::Bytes(sep) => match sep.as_slice(vm) {
            [b] if b.is_ascii() => *b as char,
            _ => {
                return Err(
                    SimpleException::new_msg(ExcType::ValueError, "sep must be a single ASCII character").into(),
                );
            }
        },
        _ => return Err(ExcType::type_error("sep must be str or bytes")),
    };

    let bytes_per_sep = match bytes_per_sep {
        Value::None => 1,
        bps_value => {
            // CPython parses `bytes_per_sep` with the `i` format (C int), so values outside
            // c_int range raise OverflowError before any computation happens.
            let raw = bps_value.as_int(vm)?;
            c_int::try_from(raw).map_err(|_| ExcType::overflow_c_int())?.into()
        }
    };

    Ok((Some(sep_char), bytes_per_sep))
}

/// `bytes.hex([sep[, bytes_per_sep]])` — CPython accepts `sep` and
/// `bytes_per_sep` as positional-or-keyword, but Monty has not threaded
/// kwarg dispatch through to the type-checking body yet.
/// `kwargs_not_supported_yet` rejects any kwarg with
/// `NotImplementedError: bytes.hex() does not yet support keyword
/// arguments` (replacing the previous `TypeError: bytes.hex() takes no
/// keyword arguments` from `into_pos_only`) while the macro takes over
/// arity validation, upgrading the too-many-args wording from
/// `bytes.hex expected at most 2 arguments, got N` to CPython's
/// `bytes.hex() takes at most 2 arguments (N given)`. Fields become real
/// kwargs and the flag goes away when the kwarg dispatch is plumbed
/// through.
#[derive(FromArgs)]
#[from_args(name = "bytes.hex", style = c_named, at_most_total, kwargs_not_supported_yet)]
struct BytesHexArgs {
    #[from_args(default = Value::None)]
    sep: Value,
    #[from_args(default = Value::None)]
    bytes_per_sep: Value,
}

// =============================================================================
// Class and static methods on bytes type
// =============================================================================

/// Implements Python's `bytes.fromhex(string)` classmethod.
///
/// Creates bytes from a hexadecimal string. Whitespace is allowed between byte pairs,
/// but not between the two digits of a byte.
pub fn bytes_fromhex(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let hex_value = args.get_one_arg("bytes.fromhex", vm.heap)?;
    defer_drop!(hex_value, vm);

    let hex_value_py = hex_value.py_value(vm);
    let hex_chars: Box<dyn Iterator<Item = char> + '_> = match &hex_value_py {
        PyValue::Str(value) => Box::new(value.as_str(vm).chars()),
        PyValue::Bytes(value) => Box::new(value.as_slice(vm).iter().copied().map(char::from)),
        PyValue::ByteArray(value) => Box::new(value.get(vm.heap).as_slice().iter().copied().map(char::from)),
        _ => {
            let t = hex_value.py_type_name(vm);
            return Err(ExcType::type_error(format!(
                "fromhex() argument must be str or bytes-like, not {t}"
            )));
        }
    };

    // CPython allows whitespace BETWEEN byte pairs, but NOT within a pair.
    // - "de ad" is valid (whitespace between pairs)
    // - "d e" or "0 1" are NOT valid (whitespace within a pair)
    // - " 01 " is valid (whitespace before/after)
    //
    // Error messages:
    // - Invalid char (including whitespace in wrong place): "non-hexadecimal number found ... at position X"
    // - Odd number of valid hex digits: "must contain an even number of hexadecimal digits"

    let mut result = Vec::new();
    let mut chars = hex_chars.enumerate().peekable();

    loop {
        // Skip whitespace BETWEEN byte pairs (before the high nibble)
        while chars
            .peek()
            .is_some_and(|(_, c)| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c'))
        {
            chars.next();
        }

        // Get high nibble
        let Some((hi_pos, hi_char)) = chars.next() else {
            break; // End of string - we're done
        };

        let Some(hi_val) = hex_char_to_value(hi_char) else {
            return Err(SimpleException::new_msg(
                ExcType::ValueError,
                format!("non-hexadecimal number found in fromhex() arg at position {hi_pos}"),
            )
            .into());
        };

        // Get low nibble - must be IMMEDIATELY after high nibble (no whitespace)
        let Some((lo_pos, lo_char)) = chars.next() else {
            // End of string after high nibble = odd number of hex digits
            return Err(SimpleException::new_msg(
                ExcType::ValueError,
                "fromhex() arg must contain an even number of hexadecimal digits",
            )
            .into());
        };

        let Some(lo_val) = hex_char_to_value(lo_char) else {
            // Invalid character (including whitespace) in low nibble position
            return Err(SimpleException::new_msg(
                ExcType::ValueError,
                format!("non-hexadecimal number found in fromhex() arg at position {lo_pos}"),
            )
            .into());
        };

        result.push((hi_val << 4) | lo_val);
    }

    Ok(allocate_bytes(result, vm.heap))
}

/// Converts a hex character to its numeric value.
fn hex_char_to_value(c: char) -> Option<u8> {
    match c {
        '0'..='9' => Some(c as u8 - b'0'),
        'a'..='f' => Some(c as u8 - b'a' + 10),
        'A'..='F' => Some(c as u8 - b'A' + 10),
        _ => None,
    }
}

// =============================================================================
// Helper function for bytes allocation
// ======================================================================
/// Allocates bytes on the heap.
pub(crate) fn allocate_bytes(bytes: Vec<u8>, heap: &Heap) -> Value {
    Value::allocate(Bytes::new(bytes), heap)
}

/// Source representation retained by a bytes iterator.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
enum BytesIteratorSource {
    Intern(BytesId),
    Heap(HeapId),
}

/// Iterator yielding integer elements from bytes storage.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct BytesIterator {
    source: BytesIteratorSource,
    index: usize,
    #[serde(default)]
    bytearray: bool,
}

impl BytesIterator {
    pub(crate) fn py_type(&self) -> Type {
        if self.bytearray {
            Type::ByteArrayIterator
        } else {
            Type::BytesIterator
        }
    }

    /// Allocates an iterator over interned bytes.
    pub(crate) fn from_intern(id: BytesId, vm: &mut VM<'_>) -> Value {
        Self::allocate(BytesIteratorSource::Intern(id), vm)
    }

    /// Allocates an iterator retaining heap bytes.
    pub(crate) fn from_heap(id: HeapId, vm: &mut VM<'_>) -> Value {
        Self::allocate(BytesIteratorSource::Heap(id), vm)
    }

    /// Returns a retained heap source, if the bytes are not interned.
    pub(crate) fn source_id(&self) -> Option<HeapId> {
        match self.source {
            BytesIteratorSource::Intern(_) => None,
            BytesIteratorSource::Heap(id) => Some(id),
        }
    }

    /// Returns the number of bytes not yet yielded.
    pub(crate) fn size_hint(&self, vm: &VM<'_>) -> usize {
        self.as_slice(vm).len().saturating_sub(self.index)
    }

    /// Borrows the source bytes.
    fn as_slice<'a>(&self, vm: &'a VM<'_>) -> &'a [u8] {
        match self.source {
            BytesIteratorSource::Intern(id) => vm.interns.get_bytes(id),
            BytesIteratorSource::Heap(id) => match vm.heap.get(id) {
                HeapData::Bytes(bytes) => bytes.as_slice(),
                HeapData::ByteArray(bytes) => bytes.as_slice(),
                _ => unreachable!("bytes iterator must retain bytes"),
            },
        }
    }

    /// Allocates an iterator and retains a heap source when present.
    fn allocate(source: BytesIteratorSource, vm: &mut VM<'_>) -> Value {
        let source_id = match source {
            BytesIteratorSource::Heap(id) => Some(id),
            BytesIteratorSource::Intern(_) => None,
        };
        let bytearray = source_id.is_some_and(|id| matches!(vm.heap.get(id), HeapData::ByteArray(_)));
        let iterator = Value::allocate(Self { source, index: 0, bytearray }, vm.heap);
        if let Some(source_id) = source_id {
            vm.heap.inc_ref(source_id);
        }
        iterator
    }
}

impl HeapItem for BytesIterator {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        if let Some(id) = self.source_id() {
            stack.push(id);
        }
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, BytesIterator> {
    fn py_is_iterable(&self, _: &VM<'h>) -> bool {
        true
    }

    fn py_type(&self, vm: &VM<'h>) -> TypeRef {
        self.get(vm.heap).py_type().into()
    }

    fn py_eq_impl(&self, _: &Value, _: &mut VM<'h>) -> RunResult<Option<bool>> {
        Ok(None)
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        Ok(CallResult::Value(self.clone_value(vm.heap)))
    }

    fn py_next(&mut self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let byte = {
            let iter = self.get(vm.heap);
            iter.as_slice(vm).get(iter.index).copied()
        };
        if let Some(byte) = byte {
            self.get_mut(vm.heap).index += 1;
            Ok(Some(CallResult::Value(Value::Int(i64::from(byte)))))
        } else {
            self.get_mut(vm.heap).index = usize::MAX;
            Ok(None)
        }
    }
}

/// Membership for `item in <bytes>`, shared by heap and interned containers.
///
/// CPython accepts a bytes-like probe (substring) or an integer (byte value);
/// an integer outside `range(0, 256)` is a `ValueError`, anything else a `TypeError`.
pub(crate) fn bytes_contains(container: &[u8], item: &Value, vm: &VM<'_>) -> RunResult<bool> {
    // `None` marks an integer probe that cannot be a byte, keeping the range
    // error in one place. A `LongInt` never fits in a `u8` by construction — it
    // exists precisely because the value overflowed `i64`.
    let byte = match item {
        Value::Int(i) => Some(*i),
        Value::Bool(b) => Some(i64::from(*b)),
        Value::InternLongInt(_) => None,
        Value::Ref(id) if matches!(vm.heap.get(*id), HeapData::LongInt(_)) => None,
        // A bytes-like probe is a substring test.
        Value::InternBytes(_) | Value::Ref(_) => {
            let needle = extract_bytes_only(item, vm)?;
            // An empty needle is in everything, and `find_subsequence` rejects it.
            return Ok(needle.is_empty() || find_subsequence(container, needle, vm.heap)?.is_some());
        }
        other => {
            return Err(ExcType::type_error(format!(
                "a bytes-like object is required, not '{}'",
                other.py_type_name(vm)
            )));
        }
    };
    match byte.and_then(|b| u8::try_from(b).ok()) {
        Some(b) => Ok(container.contains(&b)),
        None => Err(ExcType::value_error("byte must be in range(0, 256)")),
    }
}

// The view resolves heap bytes on each borrow, while interned buffers stay immutable.
enum BytesView<'a, 'h> {
    Interned(&'a [u8]),
    Heap(&'a HeapObjectRead<'h, Bytes>),
}
impl<'h> HeapView<'h, [u8]> for BytesView<'_, 'h> {
    fn get<'r>(&'r self, heap: &'r HeapReader<'h>) -> &'r [u8] {
        match self {
            Self::Interned(bytes) => bytes,
            Self::Heap(value) => value.get(heap).as_slice(),
        }
    }
}
impl<'h> PyBytes<'h> {
    fn view<'a>(&'a self, vm: &VM<'h>) -> BytesView<'a, 'h> {
        match self {
            Self::Interned(id) => BytesView::Interned(vm.interns.get_bytes(*id)),
            Self::Heap(value) => BytesView::Heap(value),
        }
    }
}
#[pyattrs]
impl<'h> PyAttrs<'h> for PyBytes<'h> {
    type Receiver = PyBytes<'h>;

    /// Resolves the error handler only if the codec encounters an invalid byte sequence.
    #[pymethod(Decode)]
    fn decode(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let BytesDecodeArgs { encoding, errors } = BytesDecodeArgs::from_args(args, vm)?;
        defer_drop!(errors, vm);
        defer_drop!(encoding, vm);
        let encoding = encoding.as_ref().map_or("utf-8", |e| e.as_str(vm));
        let errors = errors.as_ref().map_or("strict", |e| e.as_str(vm));

        let codec = Codec::find(encoding).ok_or_else(|| ExcType::lookup_error_unknown_encoding(encoding))?;
        let s = codec.decode(bytes.get(vm.heap), errors)?;
        Ok(Value::from_str(s, vm.heap))
    }

    #[pymethod(Lower)]
    fn lower(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        args.check_zero_args("bytes.lower", vm.heap)?;
        let result = bytes.get(vm.heap).iter().map(|&b| b.to_ascii_lowercase()).collect();
        Ok(allocate_bytes(result, vm.heap))
    }

    #[pymethod(Upper)]
    fn upper(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        args.check_zero_args("bytes.upper", vm.heap)?;
        let result = bytes.get(vm.heap).iter().map(|&b| b.to_ascii_uppercase()).collect();
        Ok(allocate_bytes(result, vm.heap))
    }

    #[pymethod(Capitalize)]
    fn capitalize(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        args.check_zero_args("bytes.capitalize", vm.heap)?;
        let bytes = bytes.get(vm.heap);
        let mut result = Vec::with_capacity(bytes.len());
        if let Some((&first, rest)) = bytes.split_first() {
            result.push(first.to_ascii_uppercase());
            for &b in rest {
                result.push(b.to_ascii_lowercase());
            }
        }
        Ok(allocate_bytes(result, vm.heap))
    }

    #[pymethod(Title)]
    fn title(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        args.check_zero_args("bytes.title", vm.heap)?;
        let bytes = bytes.get(vm.heap);
        let mut result = Vec::with_capacity(bytes.len());
        let mut prev_is_cased = false;

        for &b in bytes {
            if prev_is_cased {
                result.push(b.to_ascii_lowercase());
            } else {
                result.push(b.to_ascii_uppercase());
            }
            prev_is_cased = b.is_ascii_alphabetic();
        }

        Ok(allocate_bytes(result, vm.heap))
    }

    #[pymethod(Swapcase)]
    fn swapcase(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        args.check_zero_args("bytes.swapcase", vm.heap)?;
        let result: Vec<u8> = bytes
            .get(vm.heap)
            .iter()
            .map(|&b| {
                if b.is_ascii_uppercase() {
                    b.to_ascii_lowercase()
                } else if b.is_ascii_lowercase() {
                    b.to_ascii_uppercase()
                } else {
                    b
                }
            })
            .collect();
        Ok(allocate_bytes(result, vm.heap))
    }

    #[pymethod(Isalpha)]
    fn isalpha(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        args.check_zero_args("bytes.isalpha", vm.heap)?;
        let bytes = bytes.get(vm.heap);
        Ok(Value::Bool(
            !bytes.is_empty() && bytes.iter().all(|&b| b.is_ascii_alphabetic()),
        ))
    }

    #[pymethod(Isdigit)]
    fn isdigit(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        args.check_zero_args("bytes.isdigit", vm.heap)?;
        let bytes = bytes.get(vm.heap);
        Ok(Value::Bool(
            !bytes.is_empty() && bytes.iter().all(|&b| b.is_ascii_digit()),
        ))
    }

    #[pymethod(Isalnum)]
    fn isalnum(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        args.check_zero_args("bytes.isalnum", vm.heap)?;
        let bytes = bytes.get(vm.heap);
        Ok(Value::Bool(
            !bytes.is_empty() && bytes.iter().all(|&b| b.is_ascii_alphanumeric()),
        ))
    }

    #[pymethod(Isspace)]
    fn isspace(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        args.check_zero_args("bytes.isspace", vm.heap)?;
        let bytes = bytes.get(vm.heap);
        Ok(Value::Bool(
            !bytes.is_empty() && bytes.iter().all(|&b| is_py_whitespace(b)),
        ))
    }

    #[pymethod(Islower)]
    fn islower(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        args.check_zero_args("bytes.islower", vm.heap)?;
        let bytes = bytes.get(vm.heap);
        let mut has_cased = false;
        for &b in bytes {
            if b.is_ascii_uppercase() {
                return Ok(Value::Bool(false));
            }
            if b.is_ascii_lowercase() {
                has_cased = true;
            }
        }
        Ok(Value::Bool(has_cased))
    }

    #[pymethod(Isupper)]
    fn isupper(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        args.check_zero_args("bytes.isupper", vm.heap)?;
        let bytes = bytes.get(vm.heap);
        let mut has_cased = false;
        for &b in bytes {
            if b.is_ascii_lowercase() {
                return Ok(Value::Bool(false));
            }
            if b.is_ascii_uppercase() {
                has_cased = true;
            }
        }
        Ok(Value::Bool(has_cased))
    }

    #[pymethod(Isascii)]
    fn isascii(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        {
            args.check_zero_args("bytes.isascii", vm.heap)?;
            Ok(Value::Bool(bytes.get(vm.heap).iter().all(|&b| b <= 127)))
        }
    }

    #[pymethod(Istitle)]
    fn istitle(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        args.check_zero_args("bytes.istitle", vm.heap)?;
        let bytes = bytes.get(vm.heap);
        if bytes.is_empty() {
            return Ok(Value::Bool(false));
        }

        let mut prev_cased = false;
        let mut has_cased = false;

        for &b in bytes {
            if b.is_ascii_uppercase() {
                if prev_cased {
                    return Ok(Value::Bool(false));
                }
                prev_cased = true;
                has_cased = true;
            } else if b.is_ascii_lowercase() {
                if !prev_cased {
                    return Ok(Value::Bool(false));
                }
                prev_cased = true;
                has_cased = true;
            } else {
                prev_cased = false;
            }
        }

        Ok(Value::Bool(has_cased))
    }

    #[pymethod(Count)]
    fn count(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_count(bytes, args, vm)
    }

    #[pymethod(Find)]
    fn find(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_find(bytes, args, vm)
    }

    #[pymethod(Rfind)]
    fn rfind(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_rfind(bytes, args, vm)
    }

    #[pymethod(Index)]
    fn index(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_index(bytes, args, vm)
    }

    #[pymethod(Rindex)]
    fn rindex(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_rindex(bytes, args, vm)
    }

    #[pymethod(Startswith)]
    fn startswith(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_startswith(bytes, args, vm)
    }

    #[pymethod(Endswith)]
    fn endswith(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_endswith(bytes, args, vm)
    }

    #[pymethod(Strip)]
    fn strip(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_strip(bytes, args, vm)
    }

    #[pymethod(Lstrip)]
    fn lstrip(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_lstrip(bytes, args, vm)
    }

    #[pymethod(Rstrip)]
    fn rstrip(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_rstrip(bytes, args, vm)
    }

    #[pymethod(Removeprefix)]
    fn removeprefix(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_removeprefix(bytes, args, vm)
    }

    #[pymethod(Removesuffix)]
    fn removesuffix(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_removesuffix(bytes, args, vm)
    }

    #[pymethod(Split)]
    fn split(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_split(bytes, args, vm)
    }

    #[pymethod(Rsplit)]
    fn rsplit(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_rsplit(bytes, args, vm)
    }

    #[pymethod(Splitlines)]
    fn splitlines(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_splitlines(bytes, args, vm)
    }

    #[pymethod(Partition)]
    fn partition(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_partition(bytes, args, vm)
    }

    #[pymethod(Rpartition)]
    fn rpartition(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_rpartition(bytes, args, vm)
    }

    #[pymethod(Replace)]
    fn replace(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_replace(bytes, args, vm)
    }

    #[pymethod(Center)]
    fn center(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_center(bytes, args, vm)
    }

    #[pymethod(Ljust)]
    fn ljust(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_ljust(bytes, args, vm)
    }

    #[pymethod(Rjust)]
    fn rjust(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_rjust(bytes, args, vm)
    }

    #[pymethod(Zfill)]
    fn zfill(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_zfill(bytes, args, vm)
    }

    #[pymethod(Expandtabs)]
    fn expandtabs(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        bytes_expandtabs(&this.view(vm), args, vm)
    }

    #[pymethod(Join)]
    fn join(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        {
            let iterable = args.get_one_arg("bytes.join", vm.heap)?;
            bytes_join(bytes, iterable, vm)
        }
    }

    #[pymethod(Hex)]
    fn hex(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let bytes = &bytes;
        bytes_hex(bytes, args, vm)
    }

    #[pymethod(Translate)]
    fn translate(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let bytes = this.view(vm);
        let BytesTranslateArgs { table, delete } = BytesTranslateArgs::from_args(args, vm)?;
        defer_drop!(table, vm);
        defer_drop!(delete, vm);

        let table_arr: Option<[u8; 256]> = match table {
            Value::None => None,
            v => {
                let slice = v.try_as_bytes(vm)?;
                let Ok(arr) = <[u8; 256]>::try_from(slice) else {
                    return Err(ExcType::value_error("translation table must be 256 characters long"));
                };
                Some(arr)
            }
        };

        let mut delete_mask = [false; 256];
        let has_delete = match delete {
            None => false,
            Some(v) => {
                let slice = v.try_as_bytes(vm)?;
                for &b in slice {
                    delete_mask[usize::from(b)] = true;
                }
                !slice.is_empty()
            }
        };

        let src = bytes.get(vm.heap);
        check_repeat_size(src.len(), 1, &vm.heap.tracker)?;
        let mut result = Vec::with_capacity(src.len());

        for chunk in src.chunks(SCAN_CHUNK) {
            vm.heap.tracker.check_time()?;
            match (&table_arr, has_delete) {
                (None, false) => result.extend_from_slice(chunk),
                (None, true) => {
                    for &b in chunk {
                        if !delete_mask[usize::from(b)] {
                            result.push(b);
                        }
                    }
                }
                (Some(tab), false) => {
                    for &b in chunk {
                        result.push(tab[usize::from(b)]);
                    }
                }
                (Some(tab), true) => {
                    for &b in chunk {
                        if !delete_mask[usize::from(b)] {
                            result.push(tab[usize::from(b)]);
                        }
                    }
                }
            }
        }

        Ok(allocate_bytes(result, vm.heap))
    }

    #[pyclassmethod(Maketrans)]
    fn maketrans(_: StaticStrings, _: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        let args = args.reject_kwargs("bytes.maketrans", vm.heap)?;
        let (frm_val, to_val) = args.get_two_args("maketrans", vm.heap)?;
        defer_drop!(frm_val, vm);
        defer_drop!(to_val, vm);

        let frm = frm_val.try_as_bytes(vm)?;
        let to = to_val.try_as_bytes(vm)?;

        if frm.len() != to.len() {
            return Err(ExcType::value_error("maketrans arguments must have same length"));
        }

        let mut table: [u8; 256] = array::from_fn(|i| u8::try_from(i).unwrap_or(0));
        for (i, (&f, &t)) in frm.iter().zip(to.iter()).enumerate() {
            vm.heap.tracker.check_time_every(i)?;
            table[usize::from(f)] = t;
        }

        Ok(CallResult::Value(allocate_bytes(table.to_vec(), vm.heap)))
    }

    #[pyclassmethod(Fromhex)]
    fn fromhex(_name: StaticStrings, _class: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        bytes_fromhex(args, vm).map(CallResult::Value)
    }
}

// =============================================================================
// Translation
// =============================================================================

/// Argument shape for `bytes.translate(table, /, delete=b'')`.
#[derive(FromArgs)]
#[from_args(name = "translate", at_most_total)]
struct BytesTranslateArgs {
    #[from_args(pos_only)]
    table: Value,
    #[from_args(default)]
    delete: Option<Value>,
}
