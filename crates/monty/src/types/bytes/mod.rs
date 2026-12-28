//! Immutable bytes storage, construction, hashing and Python methods.

mod iterator;
mod search;
mod sequence;

use std::{array, cell::Cell, fmt::Write, mem, ops, str};

pub(crate) use iterator::BytesIterator;
use monty_macros::pyattrs;
pub use monty_types::{bytes_repr, bytes_repr_fmt};
use num_traits::ToPrimitive;
pub(super) use search::contains_subsequence;
pub(super) use sequence::{ByteSequence, byte_value, fill_repeated, hex_data, parse_bytes_hex_args};

use super::{LazyHeapSet, PyTrait, Type, TypeRef};
use crate::{
    args::{ArgValues, FromArgs, StrArg},
    builtins::{Builtins, BuiltinsFunctions},
    bytecode::{CallResult, VM},
    codecs::Codec,
    comparison::{RichCompareOp, compare_bytes},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    frozen::{FrozenFunction, FrozenFunctions},
    hash::{HashValue, hash_python_bytes},
    heap::{DropGuard, Heap, HeapId, HeapItem, HeapObjectRead, HeapReader, heap_read_ref_as_field},
    heap_traits::DropWithContext,
    identity::Identity,
    intern::{BytesId, StaticStrings},
    modules::ModuleFunctions,
    percent_format::percent_format_bytes,
    py_attrs::PyAttrs,
    py_value::PyValue,
    resource_checks::{check_repeat_size, try_vec_with_capacity},
    string_builder::BytesBuilder,
    types::{iter::checked_preallocation_hint, py_trait::PyObjectIdentity},
    value::{Value, eq_bytes},
};

/// Bytes scanned between `check_time()` polls.
const SCAN_CHUNK: usize = 64 * 1024;

/// Budgets a copy while its source is still live.
pub(crate) fn copy_buffer(bytes: &[u8], heap: &HeapReader<'_>) -> RunResult<Vec<u8>> {
    heap.tracker().check_allocation(bytes.len())?;
    Ok(bytes.to_vec())
}

/// Heap bytes cache their hash only for the lifetime of the running interpreter.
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

/// Validates each byte before advancing the source.
pub(crate) const BYTES_SOURCE: &str = r#"
def __monty_bytes(object, iter_type, buffer_type, append_byte, type_error, type_type, next_fn, stop_iteration):
    try:
        iterator = iter_type(object)
    except type_error:
        raise type_error(f"cannot convert '{type_type(object).__name__}' object to bytes")
    result = buffer_type()
    while True:
        try:
            item = next_fn(iterator)
        except stop_iteration:
            break
        append_byte(result, item)
    return result.getvalue()
"#;

impl Bytes {
    /// Takes ownership of the byte buffer and allocates its Python value.
    pub(crate) fn allocate(bytes: Vec<u8>, heap: &Heap) -> Value {
        Value::allocate(Self::new(bytes), heap)
    }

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

    /// Cache the same content hash used by interned bytes so either can look up the same key.
    fn hash(&self) -> HashValue {
        if let Some(hash) = self.1.get() {
            return hash;
        }
        let hash = hash_python_bytes(self.as_slice());
        self.1.set(Some(hash));
        hash
    }

    /// Creates bytes from the `bytes()` constructor call.
    ///
    /// - `bytes()` with no args returns empty bytes
    /// - `bytes(int)` returns bytes of that length filled with zeros
    /// - `bytes(string, encoding, errors)` encodes via the codec registry —
    ///   like CPython, a str source *requires* an encoding
    /// - `bytes(bytes)` returns the existing bytes object
    /// - `bytes(iterable)` builds bytes from an iterable of integers in `0..256`
    pub fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
        let BytesInitArgs {
            source,
            encoding,
            errors,
        } = BytesInitArgs::from_args(args, vm)?;
        defer_drop!(encoding, vm);
        defer_drop!(errors, vm);

        // bytes() with no source
        let Some(source) = source else {
            if encoding.is_some() {
                return Err(ExcType::type_error_encoding_without_string());
            }
            if errors.is_some() {
                return Err(ExcType::type_error_errors_without_string());
            }
            return Ok(CallResult::Value(Self::allocate(Vec::new(), vm.heap)));
        };

        let mut input = DropGuard::new(source, vm);
        let (source, vm) = input.as_parts_mut();

        // Synchronous path
        if let Some(value) = Self::try_init_sync(vm, source, encoding.as_ref(), errors.as_ref())? {
            return Ok(CallResult::Value(value));
        }

        // Suspendable path
        let (source, vm) = input.into_parts();
        vm.call_frozen_exact(
            FrozenFunction::Bytes,
            [
                source,
                Value::Builtin(Builtins::Type(Type::Iterator)),
                Value::Builtin(Builtins::Type(Type::BytesIo)),
                Value::ModuleFunction(ModuleFunctions::Frozen(FrozenFunctions::AppendByte)),
                Value::Builtin(Builtins::Type(Type::TypeError)),
                Value::Builtin(Builtins::Type(Type::Type)),
                Value::Builtin(Builtins::Function(BuiltinsFunctions::Next)),
                Value::Builtin(Builtins::Type(Type::StopIteration)),
            ],
        )
    }

    /// Runs synchronously in these cases. `Ok(None)` leaves the source for the fallback.
    ///
    /// - Existing bytes, returned as-is.
    /// - Text with an encoding.
    /// - A size from an integer or `__index__`.
    /// - An iterable that needs no Python execution or suspension.
    /// - Invalid encoding arguments or non-iterable input.
    fn try_init_sync(
        vm: &mut VM<'_>,
        source: &mut Value,
        encoding: Option<&StrArg>,
        errors: Option<&StrArg>,
    ) -> RunResult<Option<Value>> {
        match (source.py_value(vm), encoding, errors) {
            (PyValue::Str(s), Some(encoding), errors) => {
                let data = encode_text(s.as_str(vm), encoding, errors, vm)?;
                return Ok(Some(Self::allocate(data, vm.heap)));
            }
            (PyValue::MemoryView(view), None, None) => {
                return Ok(Some(Self::allocate(view.get(vm.heap).to_vec(vm)?, vm.heap)));
            }
            (PyValue::ByteArray(data), None, None) => {
                let bytes = copy_buffer(data.get(vm.heap).as_slice(), vm.heap)?;
                return Ok(Some(Self::allocate(bytes, vm.heap)));
            }
            (PyValue::Bytes(_), None, None) => return Ok(Some(mem::replace(source, Value::Undefined))),
            (PyValue::Str(_), None, _) => return Err(ExcType::type_error_string_without_encoding()),
            (_, Some(_), _) => return Err(ExcType::type_error_encoding_without_string()),
            (_, None, Some(_)) => return Err(ExcType::type_error_errors_without_string()),
            (_, None, None) => {}
        }

        if let Some(data) = try_bytes_from_size(source, vm)? {
            return Ok(Some(Self::allocate(data, vm.heap)));
        }
        if source.py_type(vm).is_sync_iterable() {
            return Self::init_sync(vm, source).map(Some);
        }
        if !source.py_is_iterable(vm) {
            return Err(ExcType::type_error_bytes_init(&source.py_type_name(vm)));
        }
        Ok(None)
    }

    fn init_sync(vm: &mut VM<'_>, source: &Value) -> RunResult<Value> {
        let iterator = source.py_iter(vm)?.require_synchronous(vm)?;
        let data = collect_iterator(iterator, vm, index_byte)?;
        Ok(Self::allocate(data, vm.heap))
    }
}

/// The bytes constructor uses the plural "bytes" in its range error.
pub(super) fn index_byte(item: &Value, vm: &mut VM<'_>) -> RunResult<u8> {
    u8::try_from(item.saturating_index(vm)?).map_err(|_| ExcType::value_error_bytes_range())
}

/// Validate and collect each item before advancing the iterator.
pub(super) fn collect_iterator(
    iterator: Value,
    vm: &mut VM<'_>,
    convert: impl Fn(&Value, &mut VM<'_>) -> RunResult<u8>,
) -> RunResult<Vec<u8>> {
    defer_drop!(iterator, vm);
    let mut iterator = iterator.read(vm);
    let tracker = vm.heap.tracker();
    let hint = checked_preallocation_hint(iterator.iter_size_hint(vm), 1, tracker)?;
    let mut bytes = BytesBuilder::with_capacity(hint, tracker)?;

    while let Some(item) = iterator.py_next(vm)? {
        let byte = {
            defer_drop!(item, vm);
            convert(item, vm)?
        };
        bytes.push_slice(&[byte])?;
        tracker.check_memory_time_every(bytes.len())?;
    }

    Ok(bytes.finish())
}

/// Encoding defaults to strict error handling.
pub(super) fn encode_text(text: &str, encoding: &StrArg, errors: Option<&StrArg>, vm: &VM<'_>) -> RunResult<Vec<u8>> {
    let encoding = encoding.as_str(vm);
    let codec = Codec::find(encoding).ok_or_else(|| ExcType::lookup_error_unknown_encoding(encoding))?;
    let errors = errors.map_or("strict", |value| value.as_str(vm));
    codec.encode(text, errors, vm.heap.tracker())
}

/// Allocates the zero-filled buffer for `bytes(count)`.
fn bytes_from_count(count: i64, vm: &VM<'_>) -> RunResult<Vec<u8>> {
    if count < 0 {
        return Err(ExcType::value_error_negative_bytes_count());
    }
    // A count that fits i64 can still exceed usize on wasm32.
    let size = usize::try_from(count).map_err(|_| ExcType::overflow_index_sized_int())?;
    check_repeat_size(size, 1, vm.heap.tracker())?;
    let mut bytes = try_vec_with_capacity(size)?;
    bytes.resize(size, 0);
    Ok(bytes)
}

/// Attempts to interpret `source` as an integer count for `bytes(count)` via `__index__`.
pub(super) fn try_bytes_from_size(source: &Value, vm: &mut VM<'_>) -> RunResult<Option<Vec<u8>>> {
    let count = match source {
        Value::Int(n) => *n,
        Value::Bool(b) => i64::from(*b),
        _ => {
            let index = match source.py_index_impl_sync(vm) {
                Ok(Some(index)) => index,
                Ok(None) => return Ok(None),
                Err(e) if e.is_catchable(ExcType::TypeError) => {
                    e.drop_with(vm);
                    return Ok(None);
                }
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

/// Returns true if the byte is Python ASCII whitespace.
///
/// Python considers these bytes as whitespace: space, tab, newline, carriage return,
/// vertical tab (0x0b), and form feed (0x0c). Note: Rust's `is_ascii_whitespace()`
/// does not include vertical tab (0x0b).
#[inline]
fn is_py_whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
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

impl<'h> ByteSequence<'h> for PyBytes<'h> {
    const TYPE: Type = Type::Bytes;

    fn as_bytes<'a>(&'a self, vm: &'a VM<'h>) -> &'a [u8] {
        self.as_slice(vm)
    }

    fn allocate_result(bytes: Vec<u8>, heap: &Heap) -> Value {
        Bytes::allocate(bytes, heap)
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
            Self::Heap(value) => Ok(CallResult::Value(BytesIterator::from_heap(value.id(), vm))),
        }
    }

    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        match self {
            Self::Interned(id) => Ok(Some(vm.interns.bytes_hash(*id))),
            Self::Heap(value) => Ok(Some(value.get(vm.heap).hash())),
        }
    }

    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::Bytes.into()
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        match self {
            Self::Interned(id) => Value::InternBytes(*id).py_eq_impl(other, vm),
            Self::Heap(value) => Ok(eq_bytes(value.get(vm.heap).as_slice(), other, vm)),
        }
    }

    fn py_richcompare_impl(&self, other: &Value, op: RichCompareOp, vm: &mut VM<'h>) -> RunResult<Value> {
        if op.is_equality() {
            Ok(op.equality_result(self.py_eq_impl(other, vm)?))
        } else {
            Ok(compare_bytes(self.as_slice(vm), other, op, vm))
        }
    }

    fn py_len_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        i64::try_from(self.as_slice(vm).len())
            .map(|length| Some(CallResult::Value(Value::Int(length))))
            .map_err(|_| ExcType::overflow_c_ssize_t())
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        Ok(bytes_repr_fmt(self.as_slice(vm), f)?)
    }

    fn py_contains_impl(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        self.contains(item, vm).map(Some)
    }

    fn py_mul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.repeat(other, vm)
    }

    fn py_rmul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.py_mul_impl(other, vm)
    }

    fn py_add_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.add(other, vm)
    }

    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        self.getitem(key, vm)
    }

    fn py_mod_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        match self {
            Self::Interned(id) => percent_format_bytes(&*vm.heap.protect(vm.interns.get_bytes(*id)), other, vm),
            Self::Heap(bytes) => {
                let template = heap_read_ref_as_field!(bytes, Bytes, 0);
                percent_format_bytes(&template.as_slice(), other, vm)
            }
        }
        .map(|bytes| Some(Bytes::allocate(bytes, vm.heap)))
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

impl HeapItem for Bytes {
    fn py_dec_ref_ids(&mut self, _stack: &mut Vec<HeapId>) {
        // No-op: bytes don't hold Value references
    }
}

#[pyattrs(pytrait_adapters(__iter__))]
impl<'h> PyAttrs<'h> for PyBytes<'h> {
    type Receiver = PyBytes<'h>;

    #[pymethod(Decode)]
    fn decode(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.decode(args, vm)
    }

    #[pymethod(Lower)]
    fn lower(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytes.lower", vm.heap)?;
        this.lower(vm)
    }

    #[pymethod(Upper)]
    fn upper(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytes.upper", vm.heap)?;
        this.upper(vm)
    }

    #[pymethod(Capitalize)]
    fn capitalize(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytes.capitalize", vm.heap)?;
        this.capitalize(vm)
    }

    #[pymethod(Title)]
    fn title(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytes.title", vm.heap)?;
        this.title(vm)
    }

    #[pymethod(Swapcase)]
    fn swapcase(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytes.swapcase", vm.heap)?;
        this.swapcase(vm)
    }

    #[pymethod(Isalpha)]
    fn isalpha(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytes.isalpha", vm.heap)?;
        this.isalpha(vm)
    }

    #[pymethod(Isdigit)]
    fn isdigit(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytes.isdigit", vm.heap)?;
        this.isdigit(vm)
    }

    #[pymethod(Isalnum)]
    fn isalnum(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytes.isalnum", vm.heap)?;
        this.isalnum(vm)
    }

    #[pymethod(Isspace)]
    fn isspace(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytes.isspace", vm.heap)?;
        this.isspace(vm)
    }

    #[pymethod(Islower)]
    fn islower(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytes.islower", vm.heap)?;
        this.islower(vm)
    }

    #[pymethod(Isupper)]
    fn isupper(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytes.isupper", vm.heap)?;
        this.isupper(vm)
    }

    #[pymethod(Isascii)]
    fn isascii(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytes.isascii", vm.heap)?;
        this.isascii(vm)
    }

    #[pymethod(Istitle)]
    fn istitle(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytes.istitle", vm.heap)?;
        this.istitle(vm)
    }

    #[pymethod(Count)]
    fn count(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.count(args, vm)
    }

    #[pymethod(Find)]
    fn find(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.find(args, vm)
    }

    #[pymethod(Rfind)]
    fn rfind(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.rfind(args, vm)
    }

    #[pymethod(Index)]
    fn index(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.index(args, vm)
    }

    #[pymethod(Rindex)]
    fn rindex(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.rindex(args, vm)
    }

    #[pymethod(Startswith)]
    fn startswith(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.startswith(args, vm)
    }

    #[pymethod(Endswith)]
    fn endswith(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.endswith(args, vm)
    }

    #[pymethod(Strip)]
    fn strip(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.strip(args, vm)
    }

    #[pymethod(Lstrip)]
    fn lstrip(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.lstrip(args, vm)
    }

    #[pymethod(Rstrip)]
    fn rstrip(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.rstrip(args, vm)
    }

    #[pymethod(Removeprefix)]
    fn removeprefix(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.removeprefix(args, vm)
    }

    #[pymethod(Removesuffix)]
    fn removesuffix(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.removesuffix(args, vm)
    }

    #[pymethod(Split)]
    fn split(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.split(args, vm)
    }

    #[pymethod(Rsplit)]
    fn rsplit(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.rsplit(args, vm)
    }

    #[pymethod(Splitlines)]
    fn splitlines(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.splitlines(args, vm)
    }

    #[pymethod(Partition)]
    fn partition(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.partition(args, vm)
    }

    #[pymethod(Rpartition)]
    fn rpartition(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.rpartition(args, vm)
    }

    #[pymethod(Replace)]
    fn replace(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.replace(args, vm)
    }

    #[pymethod(Center)]
    fn center(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.center(args, vm)
    }

    #[pymethod(Ljust)]
    fn ljust(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.ljust(args, vm)
    }

    #[pymethod(Rjust)]
    fn rjust(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.rjust(args, vm)
    }

    #[pymethod(Zfill)]
    fn zfill(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.zfill(args, vm)
    }

    #[pymethod(Expandtabs)]
    fn expandtabs(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.expandtabs(args, vm)
    }

    #[pymethod(Join)]
    fn join(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.join(args, vm)
    }

    #[pymethod(Hex)]
    fn hex(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.hex(args, vm)
    }

    #[pymethod(Translate)]
    fn translate(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.translate(args, vm)
    }

    #[pystaticmethod(Maketrans)]
    fn maketrans(args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        bytes_maketrans("bytes.maketrans", args, vm)
    }

    #[pyclassmethod(Fromhex)]
    fn fromhex(_: StaticStrings, _: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        bytes_fromhex("bytes.fromhex", args, vm).map(|bytes| CallResult::Value(Bytes::allocate(bytes, vm.heap)))
    }
}

/// Implements Python's `bytes.fromhex(string)` classmethod.
///
/// Creates bytes from a hexadecimal string. Whitespace is allowed between byte pairs,
/// but not between the two digits of a byte.
pub(super) fn bytes_fromhex(name: &'static str, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Vec<u8>> {
    let hex_value = args.get_one_arg(name, vm.heap)?;
    defer_drop!(hex_value, vm);

    let input = hex_value
        .as_str(vm)
        .map(str::as_bytes)
        .or(hex_value.contiguous_buffer(vm)?)
        .ok_or_else(|| {
            ExcType::type_error(format!(
                "fromhex() argument must be str or bytes-like, not {}",
                hex_value.py_type_name(vm)
            ))
        })?;
    let mut result = BytesBuilder::with_capacity(0, vm.heap.tracker())?;
    let mut high = None;
    for (index, &byte) in input.iter().enumerate() {
        vm.heap.tracker().check_time_every(index)?;
        if high.is_none() && is_py_whitespace(byte) {
            continue;
        }
        let Some(digit) = hex_digit_value(byte) else {
            // CPython checks text for non-ASCII characters first. Only scan the rest on a decoding error.
            let mut position = index;
            if hex_value.is_str(vm.heap) {
                for (i, b) in input.iter().enumerate().skip(index) {
                    vm.heap.tracker().check_time_every(i)?;
                    if !b.is_ascii() {
                        position = i;
                        break;
                    }
                }
            }
            return Err(ExcType::value_error(format_args!(
                "non-hexadecimal number found in fromhex() arg at position {position}"
            )));
        };
        if let Some(hi) = high.take() {
            result.push_slice(&[(hi << 4) | digit])?;
        } else {
            high = Some(digit);
        }
    }
    if high.is_some() {
        return Err(ExcType::value_error(
            "fromhex() arg must contain an even number of hexadecimal digits",
        ));
    }
    Ok(result.finish())
}

/// Converts a hex character to its numeric value.
fn hex_digit_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Build an immutable translation table.
pub(super) fn bytes_maketrans(name: &'static str, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let args = args.reject_kwargs(name, vm.heap)?;
    let (frm_val, to_val) = args.get_two_args("maketrans", vm.heap)?;
    defer_drop!(frm_val, vm);
    defer_drop!(to_val, vm);

    let frm = frm_val.try_as_buffer(vm)?;
    let to = to_val.try_as_buffer(vm)?;

    if frm.len() != to.len() {
        return Err(ExcType::value_error("maketrans arguments must have same length"));
    }

    let mut table: [u8; 256] = array::from_fn(|i| u8::try_from(i).unwrap_or(0));
    for (i, (&f, &t)) in frm.iter().zip(to.iter()).enumerate() {
        vm.heap.tracker().check_time_every(i)?;
        table[usize::from(f)] = t;
    }

    Ok(CallResult::Value(Bytes::allocate(table.to_vec(), vm.heap)))
}
